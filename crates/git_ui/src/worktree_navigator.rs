use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use collections::{BTreeSet, HashMap, HashSet};
use git::repository::{
    UpstreamTrackingStatus, Worktree as GitWorktree, WorktreeStatus,
    original_repo_path_from_common_dir,
};
use gpui::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, PromptLevel, Render, ScrollHandle,
    Subscription, Task, WeakEntity, Window,
};
use project::git_store::{GitStoreEvent, RepositoryEvent};
use serde::{Deserialize, Serialize};
use settings::{GitDiffBaseSetting, SidebarSide};
use terminal::{Event as TerminalEvent, TaskStatus, Terminal};
use ui::{CommonAnimationExt, ContextMenu, ListItem, Tooltip, prelude::*, right_click_menu};
use util::{ResultExt, path_list::PathList};
use workspace::{
    MultiWorkspace, MultiWorkspaceEvent, OpenMode, ProjectGroupKey, RemovalIntent, Sidebar,
    SidebarEvent, Workspace,
};

use crate::{branch_diff::BranchDiff, project_diff::ProjectDiff};

#[derive(PartialEq, Eq)]
struct ProjectEntry {
    key: ProjectGroupKey,
    repository_dir: Option<PathBuf>,
    worktrees: Vec<GitWorktree>,
    error: Option<String>,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
enum NavigatorProjectId {
    Repository(PathBuf),
    Folders(Vec<PathBuf>),
}

impl NavigatorProjectId {
    fn root(&self) -> Option<&Path> {
        match self {
            Self::Repository(directory)
                if directory.file_name().is_some_and(|name| name == ".git") =>
            {
                directory.parent()
            }
            Self::Repository(directory) => Some(directory.as_path()),
            Self::Folders(paths) => paths.first().map(PathBuf::as_path),
        }
    }

    fn matches(&self, other: &Self) -> bool {
        self == other
            || self
                .root()
                .zip(other.root())
                .is_some_and(|(left, right)| left == right)
    }
}

impl ProjectEntry {
    fn id(&self) -> NavigatorProjectId {
        match &self.repository_dir {
            Some(directory) => NavigatorProjectId::Repository(directory.clone()),
            None => NavigatorProjectId::Folders(self.key.path_list().paths().to_vec()),
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct SerializedNavigator {
    width: Option<f32>,
    pinned_worktrees: Vec<PathBuf>,
    worktree_order: Vec<PathBuf>,
    project_order: Vec<NavigatorProjectId>,
    hidden_worktrees: BTreeSet<PathBuf>,
    hidden_projects: BTreeSet<NavigatorProjectId>,
    collapsed_projects: BTreeSet<NavigatorProjectId>,
    open_workspaces: Vec<Vec<PathBuf>>,
}

struct WorktreeRow {
    path: PathBuf,
    label: SharedString,
    can_delete: bool,
}

#[derive(Clone)]
struct DraggedWorktree {
    navigator_id: gpui::EntityId,
    project: NavigatorProjectId,
    path: PathBuf,
    label: SharedString,
    index: usize,
    pinned: bool,
}

#[derive(Clone)]
struct DraggedProject {
    navigator_id: gpui::EntityId,
    project: NavigatorProjectId,
    label: SharedString,
    index: usize,
}

impl Render for DraggedProject {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .px_2()
            .py_1()
            .gap_1()
            .bg(cx.theme().colors().panel_background)
            .child(Icon::new(IconName::Folder))
            .child(Label::new(self.label.clone()))
    }
}

impl Render for DraggedWorktree {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .px_2()
            .py_1()
            .gap_1()
            .bg(cx.theme().colors().panel_background)
            .child(Icon::new(IconName::GitBranch))
            .child(Label::new(self.label.clone()))
    }
}

pub struct WorktreeNavigator {
    multi_workspace: WeakEntity<MultiWorkspace>,
    focus_handle: FocusHandle,
    width: Pixels,
    scroll: ScrollHandle,
    projects: Vec<ProjectEntry>,
    requested_path: Option<PathBuf>,
    loading_paths: HashSet<PathBuf>,
    deleting_paths: HashSet<PathBuf>,
    pinned_worktrees: Vec<PathBuf>,
    worktree_order: Vec<PathBuf>,
    project_order: Vec<NavigatorProjectId>,
    hidden_worktrees: BTreeSet<PathBuf>,
    hidden_projects: BTreeSet<NavigatorProjectId>,
    collapsed_projects: BTreeSet<NavigatorProjectId>,
    open_workspaces: Vec<Vec<PathBuf>>,
    restoring_workspaces: Vec<Vec<PathBuf>>,
    error: Option<String>,
    refresh_task: Option<Task<()>>,
    open_tasks: Vec<Task<()>>,
    _subscriptions: Vec<Subscription>,
    repository_subscriptions: HashMap<gpui::EntityId, Subscription>,
    terminal_subscriptions: HashMap<gpui::EntityId, Subscription>,
    notified_paths: HashSet<PathBuf>,
    worktree_statuses: HashMap<PathBuf, WorktreeStatus>,
    status_task: Option<Task<()>>,
    status_refresh_pending: bool,
}

impl WorktreeNavigator {
    pub fn new(
        multi_workspace: Entity<MultiWorkspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let navigator = cx.entity().downgrade();
        let subscriptions = vec![
            cx.observe_new(move |_: &mut Terminal, _, cx| {
                let terminal = cx.entity();
                let navigator = navigator.clone();
                cx.defer(move |cx| {
                    navigator
                        .update(cx, |navigator, cx| {
                            navigator.observe_new_terminal(terminal, cx);
                        })
                        .log_err();
                });
            }),
            cx.on_release(|this, _| {
                for task in std::mem::take(&mut this.open_tasks) {
                    task.detach();
                }
            }),
            cx.subscribe_in(
                &multi_workspace,
                window,
                |this, _, event, window, cx| match event {
                    MultiWorkspaceEvent::ActiveWorkspaceChanged { .. } => {
                        this.acknowledge_active_workspace(cx);
                        cx.notify();
                    }
                    MultiWorkspaceEvent::WorkspaceAdded(_)
                    | MultiWorkspaceEvent::WorkspaceRemoved(_)
                    | MultiWorkspaceEvent::ProjectGroupsChanged => this.refresh(window, cx),
                },
            ),
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    if this.acknowledge_active_workspace(cx) {
                        cx.notify();
                    }
                    this.refresh(window, cx);
                    this.schedule_status_refresh(cx);
                }
            }),
        ];
        cx.defer_in(window, |this, window, cx| {
            this.refresh(window, cx);
            this.schedule_status_refresh(cx);
        });
        Self {
            multi_workspace: multi_workspace.downgrade(),
            focus_handle: cx.focus_handle(),
            width: px(240.),
            scroll: ScrollHandle::new(),
            projects: Vec::new(),
            requested_path: None,
            loading_paths: HashSet::default(),
            deleting_paths: HashSet::default(),
            pinned_worktrees: Vec::new(),
            worktree_order: Vec::new(),
            project_order: Vec::new(),
            hidden_worktrees: BTreeSet::default(),
            hidden_projects: BTreeSet::default(),
            collapsed_projects: BTreeSet::default(),
            open_workspaces: Vec::new(),
            restoring_workspaces: Vec::new(),
            error: None,
            refresh_task: None,
            open_tasks: Vec::new(),
            _subscriptions: subscriptions,
            repository_subscriptions: HashMap::default(),
            terminal_subscriptions: HashMap::default(),
            notified_paths: HashSet::default(),
            worktree_statuses: HashMap::default(),
            status_task: None,
            status_refresh_pending: false,
        }
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_terminal_subscriptions(cx);
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        self.sync_open_workspaces(&multi_workspace, cx);
        let groups = multi_workspace.read(cx).project_groups(cx);
        let mut projects: Vec<ProjectEntry> = Vec::new();
        let mut observed_stores = HashSet::default();
        for group in groups
            .into_iter()
            .filter(|group| group.key.host().is_none())
        {
            let representative = group
                .workspaces
                .iter()
                .find(|workspace| workspace.read(cx).project().read(cx).is_local());
            let repository = representative
                .and_then(|workspace| workspace.read(cx).project().read(cx).active_repository(cx));
            // Linked worktrees open in their own workspaces have separate Git stores.
            let git_stores: Vec<_> = group
                .workspaces
                .iter()
                .map(|workspace| workspace.read(cx).project().read(cx))
                .filter(|project| project.is_local())
                .map(|project| project.git_store().clone())
                .collect();
            for git_store in git_stores {
                let store_id = git_store.entity_id();
                observed_stores.insert(store_id);
                self.repository_subscriptions
                    .entry(store_id)
                    .or_insert_with(|| {
                        cx.subscribe_in(&git_store, window, |this, _, event, window, cx| {
                            if matches!(
                                event,
                                GitStoreEvent::RepositoryUpdated(
                                    _,
                                    RepositoryEvent::StatusesChanged
                                        | RepositoryEvent::HeadChanged
                                        | RepositoryEvent::BranchListChanged
                                        | RepositoryEvent::GitWorktreeListChanged,
                                    _
                                )
                            ) {
                                this.schedule_status_refresh(cx);
                            }
                            if matches!(
                                event,
                                GitStoreEvent::RepositoryAdded
                                    | GitStoreEvent::RepositoryRemoved(_)
                                    | GitStoreEvent::RepositoryUpdated(
                                        _,
                                        RepositoryEvent::GitWorktreeListChanged
                                            | RepositoryEvent::HeadChanged,
                                        _
                                    )
                            ) {
                                this.refresh(window, cx);
                            }
                        })
                    });
            }
            let mut worktrees = Vec::new();
            let mut repository_dir = None;
            if let Some(repository) = repository {
                // The Git store already discovers linked worktrees during its scans.
                // Reading that snapshot avoids spawning another Git process per project.
                let snapshot = repository.read(cx).snapshot();
                repository_dir = Some(snapshot.common_dir_abs_path.to_path_buf());
                worktrees.extend(snapshot.linked_worktrees().iter().cloned());
                worktrees.push(GitWorktree {
                    path: snapshot.work_directory_abs_path.to_path_buf(),
                    ref_name: snapshot
                        .branch
                        .as_ref()
                        .map(|branch| branch.name().to_string().into()),
                    sha: snapshot
                        .head_commit
                        .as_ref()
                        .map(|commit| commit.sha.clone())
                        .unwrap_or_default(),
                    is_main: !snapshot.is_linked_worktree(),
                    is_bare: false,
                });
            }
            // Workspace layouts may include extra roots, but they still share
            // one Git repository and must not repeat its worktree list.
            if repository_dir.is_some()
                && let Some(project) = projects
                    .iter_mut()
                    .find(|project| project.repository_dir == repository_dir)
            {
                project.worktrees.extend(worktrees);
                sort_worktrees(&mut project.worktrees);
            } else {
                sort_worktrees(&mut worktrees);
                projects.push(ProjectEntry {
                    key: group.key,
                    repository_dir,
                    worktrees,
                    error: None,
                });
            }
        }
        self.repository_subscriptions
            .retain(|id, _| observed_stores.contains(id));
        let mut projects = normalize_projects(projects);
        order_projects(&mut projects, &self.project_order);
        if self.projects != projects {
            self.projects = projects;
            cx.notify();
        }
    }

    fn observe_terminal(
        &mut self,
        workspace: &Entity<Workspace>,
        terminal: Entity<Terminal>,
        cx: &mut Context<Self>,
    ) {
        let id = terminal.entity_id();
        if self.terminal_subscriptions.contains_key(&id) {
            return;
        }
        let workspace = workspace.downgrade();
        let mut previous_status = terminal.read(cx).task().map(|task| task.status);
        let subscription = cx.subscribe(&terminal, move |this, terminal, event, cx| {
            let notify = match event {
                TerminalEvent::Bell => true,
                TerminalEvent::Wakeup => {
                    let status = terminal.read(cx).task().map(|task| task.status);
                    let completed = status != previous_status
                        && matches!(status, Some(TaskStatus::Completed { .. }));
                    previous_status = status;
                    completed
                }
                _ => false,
            };
            if !notify {
                return;
            }
            if let Some(workspace) = workspace.upgrade() {
                let roots = workspace.read(cx).root_paths(cx);
                let cwd = terminal.read(cx).working_directory();
                let root = cwd
                    .as_ref()
                    .and_then(|cwd| {
                        roots
                            .iter()
                            .filter(|root| cwd.starts_with(root.as_ref()))
                            .max_by_key(|root| root.components().count())
                    })
                    .or_else(|| roots.first());
                if let Some(root) = root {
                    let already_viewing =
                        this.multi_workspace
                            .upgrade()
                            .is_some_and(|multi_workspace| {
                                multi_workspace
                                    .read(cx)
                                    .workspace()
                                    .read(cx)
                                    .root_paths(cx)
                                    .iter()
                                    .any(|active_root| active_root.as_ref() == root.as_ref())
                            });
                    let changed = if already_viewing {
                        this.notified_paths.remove(root.as_ref())
                    } else {
                        this.notified_paths.insert(root.to_path_buf())
                    };
                    if changed {
                        cx.notify();
                    }
                }
            }
        });
        self.terminal_subscriptions.insert(id, subscription);
    }

    fn observe_new_terminal(&mut self, terminal: Entity<Terminal>, cx: &mut Context<Self>) {
        let workspace = self.multi_workspace.upgrade().and_then(|multi_workspace| {
            multi_workspace
                .read(cx)
                .workspaces()
                .find(|workspace| {
                    workspace
                        .read(cx)
                        .project()
                        .read(cx)
                        .local_terminal_handles()
                        .iter()
                        .any(|handle| handle.entity_id() == terminal.entity_id())
                })
                .cloned()
        });
        if let Some(workspace) = workspace {
            self.observe_terminal(&workspace, terminal, cx);
        }
    }

    fn sync_terminal_subscriptions(&mut self, cx: &mut Context<Self>) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        let workspaces: Vec<_> = multi_workspace.read(cx).workspaces().cloned().collect();
        let mut retained = HashSet::default();
        for workspace in workspaces {
            let terminals: Vec<_> = workspace
                .read(cx)
                .project()
                .read(cx)
                .local_terminal_handles()
                .iter()
                .filter_map(WeakEntity::upgrade)
                .collect();
            for terminal in terminals {
                retained.insert(terminal.entity_id());
                self.observe_terminal(&workspace, terminal, cx);
            }
        }
        self.terminal_subscriptions
            .retain(|id, _| retained.contains(id));
    }

    fn acknowledge_active_workspace(&mut self, cx: &App) -> bool {
        let previous_count = self.notified_paths.len();
        if let Some(multi_workspace) = self.multi_workspace.upgrade() {
            let roots = multi_workspace.read(cx).workspace().read(cx).root_paths(cx);
            self.notified_paths
                .retain(|path| !roots.iter().any(|root| root.as_ref() == path));
        }
        self.notified_paths.len() != previous_count
    }

    fn layout_source(&self, path: &Path, cx: &App) -> Option<Entity<Workspace>> {
        let multi_workspace = self.multi_workspace.upgrade()?;
        let multi_workspace = multi_workspace.read(cx);
        let project = self.projects.iter().find(|project| {
            project
                .worktrees
                .iter()
                .any(|worktree| worktree.path == path)
        });
        if let Some(project) = project {
            if let Some(main) = project.worktrees.iter().find(|worktree| worktree.is_main)
                && let Some(workspace) = multi_workspace.workspaces().find(|workspace| {
                    workspace
                        .read(cx)
                        .root_paths(cx)
                        .iter()
                        .any(|root| root.as_ref() == main.path)
                })
            {
                return Some(workspace.clone());
            }
            if let Some(workspace) = multi_workspace
                .workspaces()
                .find(|workspace| workspace.read(cx).project_group_key(cx) == project.key)
            {
                return Some(workspace.clone());
            }
        }
        Some(multi_workspace.workspace().clone())
    }

    fn refresh_from_git(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A burst of refresh clicks should not enqueue duplicate Git jobs. Dropping
        // the receiver does not cancel a job already in the repository's queue.
        if self
            .refresh_task
            .as_ref()
            .is_some_and(|task| !task.is_ready())
        {
            return;
        }
        self.refresh(window, cx);
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        let groups = multi_workspace.read(cx).project_groups(cx);
        let mut requested_repositories = HashSet::default();
        let requests: Vec<_> = groups
            .into_iter()
            .filter(|group| group.key.host().is_none())
            .filter_map(|group| {
                let repository = group.workspaces.iter().find_map(|workspace| {
                    let project = workspace.read(cx).project().read(cx);
                    project
                        .is_local()
                        .then(|| project.active_repository(cx))
                        .flatten()
                })?;
                let repository_dir = repository.read(cx).common_dir_abs_path.to_path_buf();
                if !requested_repositories.insert(repository_dir.clone()) {
                    return None;
                }
                Some((
                    repository_dir,
                    repository.update(cx, |repo, _| repo.worktrees()),
                ))
            })
            .collect();
        self.refresh_task =
            Some(cx.spawn(async move |this, cx| {
                let updates = futures::future::join_all(requests.into_iter().map(
                    |(repository_dir, request)| async move {
                        let result = request
                            .await
                            .context("Git worktree request cancelled")
                            .and_then(|result| result);
                        let (worktrees, error) = match result {
                            Ok(mut worktrees) => {
                                sort_worktrees(&mut worktrees);
                                (worktrees, None)
                            }
                            Err(error) => (Vec::new(), Some(format!("{error:#}"))),
                        };
                        (repository_dir, worktrees, error)
                    },
                ))
                .await;
                this.update(cx, |this, cx| {
                    let mut changed = false;
                    for (repository_dir, worktrees, error) in updates {
                        if let Some(project) = this.projects.iter_mut().find(|project| {
                            project.repository_dir.as_ref() == Some(&repository_dir)
                        }) && (project.worktrees != worktrees || project.error != error)
                        {
                            project.worktrees = worktrees;
                            project.error = error;
                            changed = true;
                        }
                    }
                    if changed {
                        cx.notify();
                    }
                    this.schedule_status_refresh(cx);
                })
                .log_err();
            }));
    }

    fn schedule_status_refresh(&mut self, cx: &mut Context<Self>) {
        // Overlapping refreshes collapse into one rerun instead of racing Git processes.
        if self
            .status_task
            .as_ref()
            .is_some_and(|task| !task.is_ready())
        {
            self.status_refresh_pending = true;
            return;
        }
        self.status_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(STATUS_REFRESH_DEBOUNCE)
                .await;
            // Requests read the latest state, so triggers during the debounce need no rerun.
            let Ok(requests) = this.update(cx, |this, cx| {
                this.status_refresh_pending = false;
                this.status_requests(cx)
            }) else {
                return;
            };
            let statuses = futures::future::join_all(
                requests
                    .into_iter()
                    .map(|(path, request)| async move { (path, request.await.log_err()) }),
            )
            .await;
            this.update(cx, |this, cx| {
                let statuses: HashMap<_, _> = statuses
                    .into_iter()
                    .filter_map(|(path, status)| Some((path, status?)))
                    .collect();
                if this.worktree_statuses != statuses {
                    this.worktree_statuses = statuses;
                    cx.notify();
                }
                if this.status_refresh_pending {
                    this.status_task = None;
                    this.schedule_status_refresh(cx);
                }
            })
            .log_err();
        }));
    }

    fn status_requests(&self, cx: &App) -> Vec<(PathBuf, Task<Result<WorktreeStatus>>)> {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return Vec::new();
        };
        let repositories: Vec<_> = multi_workspace
            .read(cx)
            .workspaces()
            .filter_map(|workspace| {
                let project = workspace.read(cx).project().read(cx);
                project
                    .is_local()
                    .then(|| project.active_repository(cx))
                    .flatten()
            })
            .collect();
        let mut requests = Vec::new();
        for project in &self.projects {
            let Some(repository_dir) = &project.repository_dir else {
                continue;
            };
            let Some(repository) = repositories.iter().find(|repository| {
                repository.read(cx).common_dir_abs_path.as_ref() == repository_dir.as_path()
            }) else {
                continue;
            };
            for worktree in &project.worktrees {
                if self.hidden_worktrees.contains(&worktree.path) {
                    continue;
                }
                let path = worktree.path.clone();
                let request = repository.read(cx).worktree_status(path.clone(), cx);
                requests.push((path, request));
            }
        }
        requests
    }

    fn sync_open_workspaces(
        &mut self,
        multi_workspace: &Entity<MultiWorkspace>,
        cx: &mut Context<Self>,
    ) {
        let open_workspaces = multi_workspace
            .read(cx)
            .workspaces()
            .filter_map(|workspace| {
                let workspace = workspace.read(cx);
                if !workspace.project().read(cx).is_local() {
                    return None;
                }
                let paths = workspace
                    .root_paths(cx)
                    .iter()
                    .map(|path| path.to_path_buf())
                    .collect::<Vec<_>>();
                (!paths.is_empty()).then_some(paths)
            })
            .collect::<Vec<_>>();
        if open_workspaces != self.open_workspaces {
            self.open_workspaces = open_workspaces;
            cx.emit(SidebarEvent::SerializeNeeded);
        }
    }

    fn restore_open_workspaces(
        &mut self,
        workspaces: Vec<Vec<PathBuf>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if workspaces.is_empty() {
            return;
        }
        self.restoring_workspaces = workspaces.clone();
        let multi_workspace = self.multi_workspace.clone();
        let window_handle = window.window_handle().downcast::<MultiWorkspace>();
        self.open_tasks
            .push(cx.spawn_in(window, async move |this, cx| {
                for paths in workspaces {
                    let result = async {
                        let (existing, app_state) =
                            multi_workspace.update(cx, |multi_workspace, cx| {
                                (
                                    multi_workspace.workspace_for_paths(
                                        &PathList::new(&paths),
                                        None,
                                        cx,
                                    ),
                                    multi_workspace.workspace().read(cx).app_state().clone(),
                                )
                            })?;
                        if existing.is_some() {
                            return Ok(());
                        }
                        for path in &paths {
                            let metadata =
                                app_state.fs.metadata(path).await?.with_context(|| {
                                    format!("Worktree no longer exists: {}", path.display())
                                })?;
                            ensure!(
                                metadata.is_dir,
                                "Not a project directory: {}",
                                path.display()
                            );
                        }
                        cx.update(|_, cx| {
                            Workspace::new_local(
                                paths.clone(),
                                app_state,
                                window_handle,
                                None,
                                None,
                                OpenMode::Add,
                                cx,
                            )
                        })?
                        .await?;
                        anyhow::Ok(())
                    }
                    .await;
                    if let Err(error) = result {
                        log::error!("Failed to reopen workspace {paths:?}: {error:#}");
                    }
                    this.update(cx, |this, _| {
                        this.restoring_workspaces
                            .retain(|restoring| restoring != &paths);
                    })
                    .ok();
                }
                this.update_in(cx, |this, window, cx| this.refresh(window, cx))
                    .ok();
            }));
    }

    fn state_changed(&self, cx: &mut Context<Self>) {
        cx.emit(SidebarEvent::SerializeNeeded);
        cx.notify();
    }

    fn toggle_pin(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.pinned_worktrees.contains(&path) {
            self.pinned_worktrees.retain(|pinned| pinned != &path);
        } else {
            self.hidden_worktrees.remove(&path);
            self.pinned_worktrees.push(path);
        }
        self.state_changed(cx);
    }

    fn reorder_project(
        &mut self,
        dragged: &DraggedProject,
        target: &NavigatorProjectId,
        cx: &mut Context<Self>,
    ) {
        if dragged.navigator_id != cx.entity().entity_id() || dragged.project.matches(target) {
            return;
        }
        let Some(from) = self
            .projects
            .iter()
            .position(|project| project.id().matches(&dragged.project))
        else {
            return;
        };
        let Some(to) = self
            .projects
            .iter()
            .position(|project| project.id().matches(target))
        else {
            return;
        };
        let project = self.projects.remove(from);
        self.projects.insert(to, project);
        self.project_order = self.projects.iter().map(ProjectEntry::id).collect();
        self.state_changed(cx);
    }

    fn reorder_worktree(
        &mut self,
        dragged: &DraggedWorktree,
        target: &Path,
        cx: &mut Context<Self>,
    ) {
        if dragged.navigator_id != cx.entity().entity_id() || dragged.path == target {
            return;
        }
        let Some(project) = self
            .projects
            .iter()
            .find(|project| project.id() == dragged.project)
        else {
            return;
        };
        let pinned = self.pinned_worktrees.contains(&dragged.path);
        if pinned != self.pinned_worktrees.iter().any(|path| path == target) {
            return;
        }
        let mut paths: Vec<_> = self
            .worktree_rows(project)
            .into_iter()
            .filter(|row| self.pinned_worktrees.contains(&row.path) == pinned)
            .map(|row| row.path)
            .collect();
        let Some(from) = paths.iter().position(|path| path == &dragged.path) else {
            return;
        };
        let Some(to) = paths.iter().position(|path| path == target) else {
            return;
        };
        let path = paths.remove(from);
        paths.insert(to, path);
        let order = if pinned {
            &mut self.pinned_worktrees
        } else {
            &mut self.worktree_order
        };
        order.retain(|path| !paths.contains(path));
        order.extend(paths);
        self.state_changed(cx);
    }

    fn remove_worktree_entry(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.notified_paths.remove(&path);
        self.pinned_worktrees.retain(|pinned| pinned != &path);
        self.hidden_worktrees.insert(path);
        self.state_changed(cx);
    }

    fn remove_project_entry(&mut self, project: NavigatorProjectId, cx: &mut Context<Self>) {
        self.hidden_projects.insert(project);
        self.state_changed(cx);
    }

    fn is_project_hidden(&self, project: &ProjectEntry) -> bool {
        let id = project.id();
        self.hidden_projects
            .iter()
            .any(|hidden| hidden.matches(&id))
    }

    fn restore_removed_entries(&mut self, cx: &mut Context<Self>) {
        self.hidden_worktrees.clear();
        self.hidden_projects.clear();
        self.state_changed(cx);
    }

    fn worktree_rows(&self, project: &ProjectEntry) -> Vec<WorktreeRow> {
        let mut rows: Vec<_> = if project.repository_dir.is_none() {
            project
                .key
                .path_list()
                .paths()
                .iter()
                .map(|path| WorktreeRow {
                    path: path.clone(),
                    label: path
                        .file_name()
                        .unwrap_or(path.as_os_str())
                        .to_string_lossy()
                        .into_owned()
                        .into(),
                    can_delete: false,
                })
                .collect()
        } else {
            project
                .worktrees
                .iter()
                .map(|worktree| WorktreeRow {
                    path: worktree.path.clone(),
                    label: worktree_label(worktree),
                    can_delete: !worktree.is_main && !worktree.is_bare,
                })
                .collect()
        };
        rows.retain(|row| !self.hidden_worktrees.contains(&row.path));
        rows.sort_by_key(|row| {
            match self
                .pinned_worktrees
                .iter()
                .position(|path| path == &row.path)
            {
                Some(index) => (false, index),
                None => (
                    true,
                    self.worktree_order
                        .iter()
                        .position(|path| path == &row.path)
                        .unwrap_or(usize::MAX),
                ),
            }
        });
        rows
    }

    fn delete_worktree(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if self.loading_paths.contains(&path) || self.deleting_paths.contains(&path) {
            return;
        }
        let candidate = self.projects.iter().find_map(|project| {
            let worktree = project
                .worktrees
                .iter()
                .find(|worktree| worktree.path == path)?;
            if worktree.is_main || worktree.is_bare {
                return None;
            }
            Some((project.repository_dir.as_ref()?, worktree_label(worktree)))
        });
        let Some((repository_dir, label)) = candidate else {
            self.error = Some(
                "Only linked Git worktrees can be deleted. The main checkout is protected.".into(),
            );
            cx.notify();
            return;
        };
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        let repository = multi_workspace.read(cx).workspaces().find_map(|workspace| {
            let repository = workspace
                .read(cx)
                .project()
                .read(cx)
                .active_repository(cx)?;
            (repository.read(cx).common_dir_abs_path.as_ref() == repository_dir.as_path())
                .then_some(repository)
        });
        let Some(repository) = repository else {
            self.error = Some("Open this project before deleting a worktree.".into());
            cx.notify();
            return;
        };
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Delete worktree \"{label}\"?"),
            Some(&format!("Permanently delete {}. Its Git branch will be kept. Workspaces containing this folder, including their terminals and agents, will close. Git will refuse deletion if the worktree has uncommitted changes.", path.display())),
            &["Cancel", "Delete worktree"],
            cx,
        );
        self.error = None;
        self.deleting_paths.insert(path.clone());
        cx.notify();
        self.open_tasks.retain(|task| !task.is_ready());
        self.open_tasks
            .push(cx.spawn_in(window, async move |this, cx| {
                let result: Result<bool> = async {
                    if answer.await? != 1 {
                        return Ok(false);
                    }
                    let removal =
                        multi_workspace.update_in(cx, |multi_workspace, window, cx| {
                            let workspaces: Vec<_> = multi_workspace
                                .workspaces()
                                .filter(|workspace| {
                                    workspace
                                        .read(cx)
                                        .root_paths(cx)
                                        .iter()
                                        .any(|root| root.as_ref() == path.as_path())
                                })
                                .cloned()
                                .collect();
                            if workspaces.is_empty() {
                                None
                            } else {
                                Some(multi_workspace.remove(
                                    workspaces,
                                    RemovalIntent::KeepProject,
                                    window,
                                    cx,
                                ))
                            }
                        })?;
                    if let Some(removal) = removal
                        && !removal.await?
                    {
                        return Ok(false);
                    }
                    repository
                        .update(cx, |repository, _| {
                            repository.remove_worktree(path.clone(), false)
                        })
                        .await
                        .context("Git worktree deletion was cancelled")??;
                    Ok(true)
                }
                .await;
                this.update_in(cx, |this, window, cx| {
                    this.deleting_paths.remove(&path);
                    match result {
                        Ok(true) => {
                            this.notified_paths.remove(&path);
                            this.pinned_worktrees.retain(|pinned| pinned != &path);
                            this.hidden_worktrees.remove(&path);
                            for project in &mut this.projects {
                                project.worktrees.retain(|worktree| worktree.path != path);
                            }
                            this.state_changed(cx);
                            this.refresh_from_git(window, cx);
                        }
                        Ok(false) => {}
                        Err(error) => {
                            this.error = Some(format!("Could not delete worktree: {error:#}"))
                        }
                    }
                    cx.notify();
                })
                .log_err();
            }));
    }

    fn select_path(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if self.deleting_paths.contains(&path) {
            return;
        }
        let mut restored = self.hidden_worktrees.remove(&path);
        for project in &self.projects {
            if project
                .worktrees
                .iter()
                .any(|worktree| worktree.path == path)
                || project.key.path_list().paths().contains(&path)
            {
                let id = project.id();
                let before = self.hidden_projects.len();
                self.hidden_projects.retain(|hidden| !hidden.matches(&id));
                restored |= before != self.hidden_projects.len();
            }
        }
        if restored {
            cx.emit(SidebarEvent::SerializeNeeded);
        }
        self.requested_path = Some(path.clone());
        self.error = None;
        if self
            .multi_workspace
            .upgrade()
            .is_some_and(|multi_workspace| {
                let workspace = multi_workspace.read(cx).workspace().read(cx);
                workspace.active_item(cx).is_some()
                    && workspace
                        .root_paths(cx)
                        .iter()
                        .any(|root| root.as_ref() == path.as_path())
            })
        {
            self.notified_paths.remove(&path);
            cx.notify();
            return;
        }
        cx.notify();
        // Keep in-flight opens alive. Cancelling a workspace load halfway through
        // can leave it registered without completing its panel restoration.
        if !self.loading_paths.insert(path.clone()) {
            return;
        }
        self.open_tasks.retain(|task| !task.is_ready());
        let multi_workspace = self.multi_workspace.clone();
        let source = match multi_workspace.update(cx, |multi_workspace, cx| {
            multi_workspace.retain_active_workspace(cx);
            multi_workspace.workspace().clone()
        }) {
            Ok(source) => source,
            Err(error) => {
                self.loading_paths.remove(&path);
                self.error = Some(format!("{error:#}"));
                return;
            }
        };
        let app_state = source.read(cx).app_state().clone();
        let layout_source = self
            .layout_source(&path, cx)
            .unwrap_or_else(|| source.clone());
        let layout = layout_source.read(cx).capture_layout(window, cx);
        let window_handle = window.window_handle().downcast::<MultiWorkspace>();
        self.open_tasks
            .push(cx.spawn_in(window, async move |this, cx| {
                let result: Result<Entity<Workspace>> = async {
                    let metadata = app_state.fs.metadata(&path).await?.with_context(|| {
                        format!("Worktree no longer exists: {}", path.display())
                    })?;
                    ensure!(
                        metadata.is_dir,
                        "Not a project directory: {}",
                        path.display()
                    );
                    let canonical = app_state.fs.canonicalize(&path).await?;
                    let existing = multi_workspace.update(cx, |multi_workspace, cx| {
                        multi_workspace.workspace_for_paths(
                            &PathList::new(std::slice::from_ref(&canonical)),
                            None,
                            cx,
                        )
                    })?;
                    let (workspace, apply_layout) = if let Some(existing) = existing {
                        (existing, false)
                    } else {
                        let workspace = cx
                            .update(|_, cx| {
                                Workspace::new_local(
                                    vec![canonical],
                                    app_state,
                                    window_handle,
                                    None,
                                    None,
                                    OpenMode::Add,
                                    cx,
                                )
                            })?
                            .await?
                            .workspace;
                        let apply_layout = !workspace
                            .read_with(cx, |workspace, _| workspace.restored_from_saved_state());
                        (workspace, apply_layout)
                    };
                    if let Some(panels) =
                        workspace.update(cx, |workspace, _| workspace.take_panels_task())
                    {
                        panels.await?;
                    }
                    if apply_layout {
                        workspace.update_in(cx, |workspace, window, cx| {
                            workspace.apply_layout(layout, window, cx)
                        })?;
                    }
                    Ok(workspace)
                }
                .await;
                this.update_in(cx, |this, window, cx| {
                    this.loading_paths.remove(&path);
                    if this.requested_path.as_ref() != Some(&path) {
                        if let Err(error) = result {
                            log::error!("Background worktree open failed: {error:#}");
                        }
                        cx.notify();
                        return;
                    }
                    match result {
                        Ok(workspace) => {
                            multi_workspace
                                .update(cx, |multi_workspace, cx| {
                                    multi_workspace.activate(workspace.clone(), None, window, cx);
                                })
                                .log_err();
                            workspace.update(cx, |workspace, cx| {
                                if workspace.active_item(cx).is_none() {
                                    if workspace
                                        .project()
                                        .read(cx)
                                        .git_store()
                                        .read(cx)
                                        .diff_base()
                                        == GitDiffBaseSetting::DefaultBranch
                                    {
                                        BranchDiff::deploy_branch_diff(workspace, window, cx);
                                    } else {
                                        ProjectDiff::deploy_at(workspace, None, window, cx);
                                    }
                                }
                            });
                        }
                        Err(error) => this.error = Some(format!("{error:#}")),
                    }
                    this.refresh(window, cx);
                    cx.notify();
                })
                .log_err();
            }));
    }

    fn add_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Add project".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            match paths
                .await
                .context("Project picker was cancelled")
                .and_then(|result| result)
            {
                Ok(Some(paths)) => {
                    if let Some(path) = paths.into_iter().next() {
                        this.update_in(cx, |this, window, cx| this.select_path(path, window, cx))
                            .log_err();
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    this.update(cx, |this, cx| {
                        this.error = Some(format!("{error:#}"));
                        cx.notify();
                    })
                    .log_err();
                }
            }
        })
        .detach();
    }
}

fn normalize_projects(projects: Vec<ProjectEntry>) -> Vec<ProjectEntry> {
    let mut known_paths: HashSet<_> = projects
        .iter()
        .filter(|project| project.repository_dir.is_some())
        .flat_map(|project| {
            project
                .worktrees
                .iter()
                .map(|worktree| worktree.path.clone())
        })
        .collect();
    known_paths.extend(projects.iter().filter_map(|project| {
        original_repo_path_from_common_dir(project.repository_dir.as_ref()?)
    }));
    let mut normalized = Vec::new();
    for project in projects {
        if project.repository_dir.is_some() {
            normalized.push(project);
        } else {
            // Restored groups can have no live workspace yet. Split their roots
            // so older multi-folder layouts do not repeat a known repository.
            for path in project.key.path_list().paths() {
                if known_paths.insert(path.clone()) {
                    normalized.push(ProjectEntry {
                        key: ProjectGroupKey::new(None, PathList::new(std::slice::from_ref(path))),
                        repository_dir: None,
                        worktrees: Vec::new(),
                        error: None,
                    });
                }
            }
        }
    }
    normalized
}

fn order_projects(projects: &mut [ProjectEntry], order: &[NavigatorProjectId]) {
    projects.sort_by_key(|project| {
        order
            .iter()
            .position(|id| id.matches(&project.id()))
            .unwrap_or(usize::MAX)
    });
}

const STATUS_REFRESH_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(500);

fn sort_worktrees(worktrees: &mut Vec<GitWorktree>) {
    worktrees.retain(|worktree| !worktree.is_bare);
    worktrees.sort_by(|a, b| b.is_main.cmp(&a.is_main).then_with(|| a.path.cmp(&b.path)));
    worktrees.dedup_by(|a, b| a.path == b.path);
}

fn worktree_label(worktree: &GitWorktree) -> SharedString {
    worktree
        .ref_name
        .as_ref()
        .map(|name| {
            SharedString::from(name.strip_prefix("refs/heads/").unwrap_or(name).to_string())
        })
        .unwrap_or_else(|| {
            let name = worktree
                .path
                .file_name()
                .unwrap_or(worktree.path.as_os_str())
                .to_string_lossy();
            format!("{name} (detached)").into()
        })
}

fn render_status(status: WorktreeStatus) -> impl IntoElement {
    let (ahead, behind) = status
        .upstream
        .map_or((0, 0), |upstream| (upstream.ahead, upstream.behind));
    h_flex()
        .flex_shrink_0()
        .gap_1()
        .when(status.changed_files > 0, |row| {
            row.child(
                Label::new(format!("●{}", status.changed_files))
                    .size(LabelSize::XSmall)
                    .color(Color::Warning),
            )
        })
        .when(ahead > 0, |row| {
            row.child(
                Label::new(format!("↑{ahead}"))
                    .size(LabelSize::XSmall)
                    .color(Color::Muted),
            )
        })
        .when(behind > 0, |row| {
            row.child(
                Label::new(format!("↓{behind}"))
                    .size(LabelSize::XSmall)
                    .color(Color::Muted),
            )
        })
}

fn status_description(status: WorktreeStatus) -> String {
    let changes = match status.changed_files {
        0 => "No uncommitted changes".to_string(),
        1 => "1 changed file".to_string(),
        count => format!("{count} changed files"),
    };
    match status.upstream {
        Some(UpstreamTrackingStatus {
            ahead: 0,
            behind: 0,
        }) => format!("{changes}, up to date with upstream"),
        Some(UpstreamTrackingStatus { ahead, behind }) => {
            format!("{changes}, {ahead} ahead and {behind} behind upstream")
        }
        None => format!("{changes}, no upstream branch"),
    }
}

fn project_label(project: &ProjectEntry) -> SharedString {
    if let Some(directory) = &project.repository_dir {
        let root =
            original_repo_path_from_common_dir(directory).unwrap_or_else(|| directory.clone());
        return root
            .file_name()
            .unwrap_or(root.as_os_str())
            .to_string_lossy()
            .into_owned()
            .into();
    }
    project
        .key
        .path_list()
        .paths()
        .iter()
        .map(|path| {
            path.file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
        })
        .collect::<Vec<_>>()
        .join(", ")
        .into()
}

impl Focusable for WorktreeNavigator {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<SidebarEvent> for WorktreeNavigator {}

impl Sidebar for WorktreeNavigator {
    fn width(&self, _: &App) -> Pixels {
        self.width
    }
    fn set_width(&mut self, width: Option<Pixels>, cx: &mut Context<Self>) {
        self.width = width.unwrap_or(px(240.)).clamp(px(180.), px(500.));
        cx.notify();
    }
    fn has_notifications(&self, _: &App) -> bool {
        !self.notified_paths.is_empty()
    }
    fn side(&self, _: &App) -> SidebarSide {
        SidebarSide::Right
    }
    fn is_threads_list_view_active(&self) -> bool {
        false
    }
    fn serialized_state(&self, _: &App) -> Option<String> {
        // Workspaces still reopening at startup must survive a save made before they finish.
        let mut open_workspaces = self.open_workspaces.clone();
        for paths in &self.restoring_workspaces {
            if !open_workspaces.contains(paths) {
                open_workspaces.push(paths.clone());
            }
        }
        serde_json::to_string(&SerializedNavigator {
            width: Some(self.width.into()),
            pinned_worktrees: self.pinned_worktrees.clone(),
            worktree_order: self.worktree_order.clone(),
            project_order: self.project_order.clone(),
            hidden_worktrees: self.hidden_worktrees.clone(),
            hidden_projects: self.hidden_projects.clone(),
            collapsed_projects: self.collapsed_projects.clone(),
            open_workspaces,
        })
        .log_err()
    }
    fn restore_serialized_state(
        &mut self,
        state: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(state) = serde_json::from_str::<SerializedNavigator>(state).log_err() {
            self.pinned_worktrees = state.pinned_worktrees;
            self.worktree_order = state.worktree_order;
            self.project_order = state.project_order;
            order_projects(&mut self.projects, &self.project_order);
            self.hidden_worktrees = state.hidden_worktrees;
            self.hidden_projects = state.hidden_projects;
            self.collapsed_projects = state.collapsed_projects;
            self.set_width(state.width.map(px), cx);
            self.restore_open_workspaces(state.open_workspaces, window, cx);
        }
    }
}

impl Render for WorktreeNavigator {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let multi_workspace = self.multi_workspace.upgrade();
        let active_path = multi_workspace.as_ref().and_then(|multi_workspace| {
            multi_workspace
                .read(cx)
                .workspace()
                .read(cx)
                .root_paths(cx)
                .into_iter()
                .next()
        });
        let mut rows = Vec::new();
        for (index, project) in self.projects.iter().enumerate() {
            let project_id = project.id();
            if self.is_project_hidden(project) {
                continue;
            }
            let expanded = !self
                .collapsed_projects
                .iter()
                .any(|collapsed| collapsed.matches(&project_id));
            let remove_id = project_id.clone();
            let dragged = DraggedProject {
                navigator_id: cx.entity().entity_id(),
                project: project_id.clone(),
                label: project_label(project),
                index,
            };
            let target_id = project_id.clone();
            let navigator_id = cx.entity().entity_id();
            rows.push(
                div()
                    .id(("draggable-project", index))
                    .debug_selector(move || format!("navigator-project-{index}"))
                    .on_drag(dragged, |dragged, _, _, cx| cx.new(|_| dragged.clone()))
                    .can_drop(move |dragged, _, _| {
                        dragged
                            .downcast_ref::<DraggedProject>()
                            .is_some_and(|dragged| dragged.navigator_id == navigator_id)
                    })
                    .drag_over::<DraggedProject>(move |row, dragged, _, cx| {
                        let row = row
                            .bg(cx.theme().colors().drop_target_background)
                            .border_color(cx.theme().colors().drop_target_border);
                        if dragged.index < index {
                            row.border_b_2()
                        } else {
                            row.border_t_2()
                        }
                    })
                    .on_drop(cx.listener(move |this, dragged: &DraggedProject, _, cx| {
                        this.reorder_project(dragged, &target_id, cx);
                        cx.stop_propagation();
                    }))
                    .child(
                        ListItem::new(("navigator-project", index))
                            .start_slot(Icon::new(if expanded {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            }))
                            .child(Label::new(project_label(project)).truncate())
                            .end_slot(
                                IconButton::new(("remove-project", index), IconName::Close)
                                    .icon_size(IconSize::Small)
                                    .aria_label("Remove project from sidebar")
                                    .tooltip(Tooltip::text(
                                        "Remove project from sidebar (keep files and sessions)",
                                    ))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.remove_project_entry(remove_id.clone(), cx);
                                    })),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this
                                    .collapsed_projects
                                    .iter()
                                    .any(|collapsed| collapsed.matches(&project_id))
                                {
                                    this.collapsed_projects
                                        .retain(|collapsed| !collapsed.matches(&project_id));
                                } else {
                                    this.collapsed_projects.insert(project_id.clone());
                                }
                                this.state_changed(cx);
                            })),
                    )
                    .into_any_element(),
            );
            if !expanded {
                continue;
            }
            for (row, worktree) in self.worktree_rows(project).into_iter().enumerate() {
                let WorktreeRow {
                    path,
                    label,
                    can_delete,
                } = worktree;
                let selected = active_path.as_deref() == Some(path.as_path());
                let loading =
                    self.loading_paths.contains(&path) || self.deleting_paths.contains(&path);
                let pinned = self.pinned_worktrees.contains(&path);
                let notified = self.notified_paths.contains(&path);
                let status = self.worktree_statuses.get(&path).copied();
                let pin_path = path.clone();
                let delete_path = path.clone();
                let menu_path = path.clone();
                let dragged = DraggedWorktree {
                    navigator_id: cx.entity().entity_id(),
                    project: project.id(),
                    path: path.clone(),
                    label: label.clone(),
                    index: row,
                    pinned,
                };
                let drop_path = path.clone();
                let drop_project = project.id();
                let navigator_id = cx.entity().entity_id();
                let mut tooltip = path.display().to_string();
                if let Some(status) = status {
                    tooltip.push('\n');
                    tooltip.push_str(&status_description(status));
                }
                if notified {
                    tooltip.push_str(
                        "\nTerminal notification: an agent rang the bell or a task finished.",
                    );
                }
                let item = ListItem::new(SharedString::from(format!(
                    "navigator-worktree-{index}-{row}"
                )))
                .indent_level(1)
                .toggle_state(selected)
                .start_slot(
                    Icon::new(if project.repository_dir.is_some() {
                        IconName::GitBranch
                    } else {
                        IconName::Folder
                    })
                    .color(if selected {
                        Color::Accent
                    } else {
                        Color::Muted
                    }),
                )
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .child(div().flex_1().min_w_0().child(Label::new(label).truncate()))
                        .when_some(status, |row, status| row.child(render_status(status)))
                        .when(notified, |row| {
                            row.child(
                                Icon::new(IconName::Bell)
                                    .size(IconSize::Small)
                                    .color(Color::Warning),
                            )
                        }),
                )
                .end_slot(
                    h_flex()
                        .w(px(48.))
                        .flex_shrink_0()
                        .child(
                            h_flex().w(px(24.)).flex_shrink_0().justify_center().child(
                                IconButton::new(("pin-worktree", row), IconName::Pin)
                                    .when(!pinned, |button| button.visible_on_hover("list_item"))
                                    .icon_size(IconSize::Small)
                                    .icon_color(if pinned { Color::Accent } else { Color::Muted })
                                    .disabled(loading)
                                    .aria_label(if pinned {
                                        "Unpin worktree"
                                    } else {
                                        "Pin worktree"
                                    })
                                    .tooltip(Tooltip::text(if pinned {
                                        "Unpin worktree"
                                    } else {
                                        "Pin worktree"
                                    }))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle_pin(pin_path.clone(), cx);
                                    })),
                            ),
                        )
                        .child(
                            h_flex()
                                .w(px(24.))
                                .flex_shrink_0()
                                .justify_center()
                                .when(loading, |controls| {
                                    controls.child(
                                        Icon::new(IconName::LoadCircle).with_rotate_animation(2),
                                    )
                                })
                                .when(can_delete && !loading, |controls| {
                                    controls.child(
                                        IconButton::new(("delete-worktree", row), IconName::Trash)
                                            .visible_on_hover("list_item")
                                            .icon_size(IconSize::Small)
                                            .icon_color(Color::Muted)
                                            .aria_label("Delete worktree")
                                            .tooltip(Tooltip::text("Delete worktree…"))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                cx.stop_propagation();
                                                this.delete_worktree(
                                                    delete_path.clone(),
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    )
                                }),
                        ),
                )
                .tooltip(Tooltip::text(tooltip))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.select_path(path.clone(), window, cx)
                }));
                let navigator = cx.entity().downgrade();
                rows.push(
                    div()
                        .id(SharedString::from(format!(
                            "draggable-worktree-{index}-{row}"
                        )))
                        .debug_selector(move || format!("navigator-worktree-{index}-{row}"))
                        .can_drop(move |dragged, _, _| {
                            dragged
                                .downcast_ref::<DraggedWorktree>()
                                .is_some_and(|dragged| {
                                    dragged.navigator_id == navigator_id
                                        && dragged.project == drop_project
                                        && dragged.pinned == pinned
                                        && !loading
                                })
                        })
                        .when(!loading, |item| {
                            item.on_drag(dragged, |dragged, _, _, cx| cx.new(|_| dragged.clone()))
                        })
                        .drag_over::<DraggedWorktree>(move |item, dragged, _, cx| {
                            let item = item
                                .bg(cx.theme().colors().drop_target_background)
                                .border_color(cx.theme().colors().drop_target_border);
                            if dragged.index < row {
                                item.border_b_2()
                            } else {
                                item.border_t_2()
                            }
                        })
                        .on_drop(cx.listener(move |this, dragged: &DraggedWorktree, _, cx| {
                            this.reorder_worktree(dragged, &drop_path, cx);
                            cx.stop_propagation();
                        }))
                        .child(
                            right_click_menu(SharedString::from(format!(
                                "navigator-row-menu-{index}-{row}"
                            )))
                            .trigger(move |_, _, _| item)
                            .menu(move |window, cx| {
                                let navigator = navigator.clone();
                                let path = menu_path.clone();
                                ContextMenu::build(window, cx, move |menu, window, _| {
                                    let Some(navigator) = navigator.upgrade() else {
                                        return menu;
                                    };
                                    let pin_path = path.clone();
                                    let remove_path = path.clone();
                                    menu.entry(
                                        if pinned {
                                            "Unpin worktree"
                                        } else {
                                            "Pin worktree"
                                        },
                                        None,
                                        window.handler_for(&navigator, move |this, _, cx| {
                                            this.toggle_pin(pin_path.clone(), cx)
                                        }),
                                    )
                                    .entry(
                                        "Remove from sidebar",
                                        None,
                                        window.handler_for(&navigator, move |this, _, cx| {
                                            this.remove_worktree_entry(remove_path.clone(), cx)
                                        }),
                                    )
                                    .when(
                                        can_delete && !loading,
                                        |menu| {
                                            menu.separator().entry(
                                                "Delete worktree…",
                                                None,
                                                window.handler_for(
                                                    &navigator,
                                                    move |this, window, cx| {
                                                        this.delete_worktree(
                                                            path.clone(),
                                                            window,
                                                            cx,
                                                        )
                                                    },
                                                ),
                                            )
                                        },
                                    )
                                })
                            }),
                        )
                        .into_any_element(),
                );
            }
            if let Some(error) = &project.error {
                rows.push(
                    div()
                        .px_3()
                        .py_1()
                        .child(
                            Label::new(error.clone())
                                .size(LabelSize::Small)
                                .color(Color::Error),
                        )
                        .into_any_element(),
                );
            }
        }
        v_flex()
            .id("worktree-navigator")
            .debug_selector(|| "worktree-navigator".into())
            .track_focus(&self.focus_handle)
            .size_full()
            .border_l_1()
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().panel_background)
            .child(
                h_flex()
                    .p_2()
                    .justify_between()
                    .child(
                        Label::new("Projects")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        IconButton::new("refresh-worktrees", IconName::ArrowCircle)
                            .tooltip(Tooltip::text("Refresh worktrees"))
                            .on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.refresh_from_git(window, cx)
                                }),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .id("navigator-projects")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .when(rows.is_empty(), |list| {
                        list.child(div().p_3().child(
                            Label::new("Add a project to see its worktrees.").color(Color::Muted),
                        ))
                    })
                    .children(rows),
            )
            .when_some(self.error.clone(), |this, error| {
                this.child(
                    div()
                        .p_2()
                        .child(Label::new(error).size(LabelSize::Small).color(Color::Error)),
                )
            })
            .child(
                v_flex()
                    .p_2()
                    .gap_1()
                    .border_t_1()
                    .border_color(cx.theme().colors().border)
                    .child(
                        Button::new("add-navigator-project", "Add project")
                            .full_width()
                            .on_click(
                                cx.listener(|this, _, window, cx| this.add_project(window, cx)),
                            ),
                    ),
            )
            .when(
                !self.hidden_worktrees.is_empty() || !self.hidden_projects.is_empty(),
                |panel| {
                    panel.child(
                        Button::new("restore-navigator-entries", "Restore removed entries")
                            .full_width()
                            .on_click(
                                cx.listener(|this, _, _, cx| this.restore_removed_entries(cx)),
                            ),
                    )
                },
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::{FakeFs, Fs};
    use gpui::{TestAppContext, VisualTestContext};
    use project::{DisableAiSettings, Project};
    use serde_json::json;
    use settings::{Settings, SettingsStore};
    use std::{path::Path, sync::Arc};
    use util::path;

    #[gpui::test]
    async fn new_worktree_uses_its_main_workspace_layout_source(cx: &mut TestAppContext) {
        let (_fs, multi_workspace, navigator, workspace_a, workspace_b, mut cx) = setup(cx).await;
        let (_repository, path) = create_linked_worktree(&workspace_a, &mut cx).await;
        multi_workspace.read_with(&cx, |workspace, _| {
            assert_eq!(workspace.workspace(), &workspace_b)
        });
        navigator.read_with(&cx, |navigator, cx| {
            assert_eq!(navigator.layout_source(&path, cx), Some(workspace_a))
        });
    }

    #[gpui::test]
    async fn reopened_saved_worktree_keeps_its_own_panel_dimensions(cx: &mut TestAppContext) {
        use workspace::dock::{DockPosition, PanelSizeState, test::TestPanel};
        let (_fs, multi_workspace, navigator, workspace_a, _workspace_b, mut cx) = setup(cx).await;
        workspace_a.update_in(&mut cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestPanel::new(DockPosition::Bottom, 100, cx));
            workspace.add_panel(panel, window, cx);
            workspace.set_panel_size_state::<TestPanel>(
                PanelSizeState {
                    size: Some(px(200.)),
                    flex: None,
                },
                window,
                cx,
            );
        });
        let repository = workspace_a
            .read_with(&cx, |workspace, cx| {
                workspace.project().read(cx).active_repository(cx)
            })
            .unwrap();
        let path = PathBuf::from(format!(
            "{}-{}",
            path!("/saved-layout"),
            rand::random::<u64>()
        ));
        repository
            .update(&mut cx, |repository, _| {
                repository.create_worktree(
                    git::repository::CreateWorktreeTarget::NewBranch {
                        branch_name: "saved-layout".into(),
                        base_sha: None,
                    },
                    path.clone(),
                )
            })
            .await
            .unwrap()
            .unwrap();
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        navigator.update_in(&mut cx, |navigator, window, cx| {
            navigator.select_path(path.clone(), window, cx)
        });
        cx.run_until_parked();
        let loaded = multi_workspace.read_with(&cx, |workspace, _| workspace.workspace().clone());
        loaded.read_with(&cx, |workspace, _| {
            assert!(!workspace.restored_from_saved_state())
        });
        loaded
            .update_in(&mut cx, |workspace, window, cx| {
                let panel = cx.new(|cx| TestPanel::new(DockPosition::Bottom, 100, cx));
                workspace.add_panel(panel, window, cx);
                workspace.set_panel_size_state::<TestPanel>(
                    PanelSizeState {
                        size: Some(px(425.)),
                        flex: None,
                    },
                    window,
                    cx,
                );
                workspace.flush_serialization(window, cx)
            })
            .await;
        cx.run_until_parked();
        multi_workspace
            .update_in(&mut cx, |workspace, window, cx| {
                workspace.remove([loaded], RemovalIntent::CloseProject, window, cx)
            })
            .await
            .unwrap();
        navigator.update_in(&mut cx, |navigator, window, cx| {
            navigator.select_path(path.clone(), window, cx)
        });
        cx.run_until_parked();
        let reopened = multi_workspace.read_with(&cx, |workspace, _| workspace.workspace().clone());
        reopened.update_in(&mut cx, |workspace, window, cx| {
            assert!(workspace.restored_from_saved_state());
            let panel = cx.new(|cx| TestPanel::new(DockPosition::Bottom, 100, cx));
            workspace.add_panel(panel, window, cx);
            assert_eq!(
                workspace.panel_size_state::<TestPanel>(cx).unwrap().size,
                Some(px(425.))
            );
        });
    }

    #[gpui::test]
    async fn inherited_layout_copies_panel_dimensions_and_visibility(cx: &mut TestAppContext) {
        use workspace::dock::{DockPosition, PanelSizeState, test::TestPanel};
        let (_fs, _multi_workspace, _navigator, source, target, mut cx) = setup(cx).await;
        for workspace in [&source, &target] {
            workspace.update_in(&mut cx, |workspace, window, cx| {
                let panel = cx.new(|cx| TestPanel::new(DockPosition::Bottom, 100, cx));
                workspace.add_panel(panel, window, cx);
            });
        }
        source.update_in(&mut cx, |workspace, window, cx| {
            workspace.set_panel_size_state::<TestPanel>(
                PanelSizeState {
                    size: Some(px(425.)),
                    flex: Some(0.35),
                },
                window,
                cx,
            );
            workspace.open_panel::<TestPanel>(window, cx);
        });
        let layout = source.update_in(&mut cx, |workspace, window, cx| {
            workspace.capture_layout(window, cx)
        });
        target.update_in(&mut cx, |workspace, window, cx| {
            workspace.apply_layout(layout, window, cx)
        });
        target.read_with(&cx, |workspace, cx| {
            assert_eq!(
                workspace.panel_size_state::<TestPanel>(cx),
                Some(PanelSizeState {
                    size: Some(px(425.)),
                    flex: Some(0.35)
                })
            );
            assert!(workspace.bottom_dock().read(cx).is_open());
        });
        source.update_in(&mut cx, |workspace, window, cx| {
            workspace.set_panel_size_state::<TestPanel>(
                PanelSizeState {
                    size: Some(px(200.)),
                    flex: None,
                },
                window,
                cx,
            );
        });
        target.read_with(&cx, |workspace, cx| {
            assert_eq!(
                workspace.panel_size_state::<TestPanel>(cx).unwrap().size,
                Some(px(425.))
            )
        });
    }

    #[gpui::test]
    async fn terminal_bell_marks_its_worktree_until_visited(cx: &mut TestAppContext) {
        let (_fs, multi_workspace, navigator, workspace_a, workspace_b, mut cx) = setup(cx).await;
        let terminal = cx.update(|_, cx| {
            let builder = terminal::TerminalBuilder::new_display_only(
                terminal::terminal_settings::CursorShape::default(),
                terminal::terminal_settings::AlternateScroll::On,
                Some(100),
                0,
                cx.background_executor(),
                util::paths::PathStyle::local(),
            );
            cx.new(|cx| builder.subscribe(cx))
        });
        navigator.update(&mut cx, |navigator, cx| {
            navigator.observe_terminal(&workspace_a, terminal.clone(), cx)
        });
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_raw_output(b"\x07", cx)
        });
        cx.run_until_parked();
        navigator.read_with(&cx, |navigator, cx| {
            assert!(
                navigator
                    .notified_paths
                    .contains(Path::new(path!("/project-a")))
            );
            assert!(
                !navigator
                    .notified_paths
                    .contains(Path::new(path!("/project-b")))
            );
            assert!(navigator.has_notifications(cx));
        });
        multi_workspace.read_with(&cx, |multi_workspace, _| {
            assert_eq!(multi_workspace.workspace(), &workspace_b)
        });
        navigator.update_in(&mut cx, |navigator, window, cx| {
            navigator.select_path(path!("/project-a").into(), window, cx)
        });
        cx.run_until_parked();
        navigator.read_with(&cx, |navigator, cx| {
            assert!(!navigator.has_notifications(cx))
        });
        // Refresh prunes this display-only fixture because the project does not own it.
        navigator.update(&mut cx, |navigator, cx| {
            navigator.observe_terminal(&workspace_a, terminal.clone(), cx)
        });
        terminal.update(&mut cx, |_, cx| cx.emit(TerminalEvent::Bell));
        cx.run_until_parked();
        navigator.read_with(&cx, |navigator, cx| {
            assert!(
                !navigator.has_notifications(cx),
                "a notification while viewing the worktree is already read"
            );
        });
        multi_workspace.update_in(&mut cx, |multi_workspace, window, cx| {
            multi_workspace.activate(workspace_b.clone(), None, window, cx);
        });
        cx.run_until_parked();
        multi_workspace.read_with(&cx, |multi_workspace, _| {
            assert_eq!(multi_workspace.workspace(), &workspace_b)
        });
        navigator.update(&mut cx, |navigator, cx| {
            navigator.observe_terminal(&workspace_a, terminal.clone(), cx)
        });
        terminal.update(&mut cx, |_, cx| cx.emit(TerminalEvent::Bell));
        cx.run_until_parked();
        navigator.read_with(&cx, |navigator, cx| {
            assert!(navigator.has_notifications(cx))
        });
        multi_workspace.update_in(&mut cx, |multi_workspace, window, cx| {
            multi_workspace.activate(workspace_a, None, window, cx);
        });
        cx.run_until_parked();
        navigator.read_with(&cx, |navigator, cx| {
            assert!(!navigator.has_notifications(cx))
        });
    }

    #[gpui::test]
    async fn ordinary_terminal_output_does_not_notify_or_redraw_navigator(cx: &mut TestAppContext) {
        let (_fs, _multi_workspace, navigator, workspace_a, _workspace_b, mut cx) = setup(cx).await;
        let terminal = cx.update(|_, cx| {
            let builder = terminal::TerminalBuilder::new_display_only(
                terminal::terminal_settings::CursorShape::default(),
                terminal::terminal_settings::AlternateScroll::On,
                Some(100),
                0,
                cx.background_executor(),
                util::paths::PathStyle::local(),
            );
            cx.new(|cx| builder.subscribe(cx))
        });
        navigator.update(&mut cx, |navigator, cx| {
            navigator.observe_terminal(&workspace_a, terminal.clone(), cx)
        });
        cx.run_until_parked();
        let changes = std::rc::Rc::new(std::cell::Cell::new(0));
        let _subscription = cx.update(|_, cx| {
            cx.observe(&navigator, {
                let changes = changes.clone();
                move |_, _| changes.set(changes.get() + 1)
            })
        });
        for _ in 0..10 {
            terminal.update(&mut cx, |terminal, cx| {
                terminal.write_output(b"working...\n", cx)
            });
            cx.run_until_parked();
        }
        assert_eq!(changes.get(), 0);
        navigator.read_with(&cx, |navigator, cx| {
            assert!(!navigator.has_notifications(cx))
        });
    }

    #[gpui::test]
    async fn restored_multi_folder_layouts_do_not_repeat_repository_entries(
        cx: &mut TestAppContext,
    ) {
        let (fs, multi_workspace, navigator, _workspace_a, _workspace_b, mut cx) = setup(cx).await;
        fs.insert_tree(path!("/scratchpad"), json!({"notes.txt": "notes"}))
            .await;
        multi_workspace.update(&mut cx, |multi_workspace, cx| {
            multi_workspace.restore_project_groups(
                vec![
                    workspace::SerializedProjectGroupState {
                        key: ProjectGroupKey::new(
                            None,
                            PathList::new(&[path!("/project-a"), path!("/scratchpad")]),
                        ),
                        expanded: true,
                    },
                    workspace::SerializedProjectGroupState {
                        key: ProjectGroupKey::new(None, PathList::new(&[path!("/scratchpad")])),
                        expanded: true,
                    },
                ],
                cx,
            );
            cx.emit(MultiWorkspaceEvent::ProjectGroupsChanged);
        });
        cx.run_until_parked();
        navigator.read_with(&cx, |navigator, _| {
            assert_eq!(
                navigator.projects.len(),
                3,
                "two repositories and one scratchpad folder"
            );
            assert_eq!(
                navigator
                    .projects
                    .iter()
                    .filter(|project| project.repository_dir.is_none())
                    .count(),
                1
            );
            assert_eq!(
                navigator
                    .projects
                    .iter()
                    .filter(|project| project_label(project).as_ref() == "project-a")
                    .count(),
                1
            );
        });
    }

    fn worktree_queries(workspace: &Entity<Workspace>, cx: &VisualTestContext) -> usize {
        workspace.read_with(cx, |workspace, cx| {
            let repository = workspace.project().read(cx).active_repository(cx).unwrap();
            let jobs = repository.read(cx).job_debug_queue().to_debug_value();
            jobs["entries"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|job| job["description"] == "worktrees")
                .count()
        })
    }

    async fn create_linked_worktree(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> (Entity<project::git_store::Repository>, PathBuf) {
        let repository = workspace
            .read_with(cx, |workspace, cx| {
                workspace.project().read(cx).active_repository(cx)
            })
            .unwrap();
        let path = PathBuf::from(path!("/linked-a"));
        repository
            .update(cx, |repository, _| {
                repository.create_worktree(
                    git::repository::CreateWorktreeTarget::NewBranch {
                        branch_name: "linked".into(),
                        base_sha: None,
                    },
                    path.clone(),
                )
            })
            .await
            .unwrap()
            .unwrap();
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        (repository, path)
    }

    #[gpui::test]
    async fn dragged_project_order_survives_refresh_and_restoration(cx: &mut TestAppContext) {
        let (_fs, multi_workspace, navigator, _workspace_a, workspace_b, mut cx) = setup(cx).await;
        let original = navigator.update(&mut cx, |navigator, cx| {
            let ids: Vec<_> = navigator.projects.iter().map(ProjectEntry::id).collect();
            navigator.collapsed_projects.extend(ids.iter().cloned());
            navigator.state_changed(cx);
            ids
        });
        cx.run_until_parked();
        let start = cx
            .debug_bounds("navigator-project-0")
            .expect("first project heading")
            .center();
        let end = cx
            .debug_bounds("navigator-project-1")
            .expect("second project heading")
            .center();
        cx.simulate_mouse_down(start, gpui::MouseButton::Left, gpui::Modifiers::default());
        cx.simulate_mouse_move(
            start + gpui::point(px(0.), px(8.)),
            Some(gpui::MouseButton::Left),
            gpui::Modifiers::default(),
        );
        cx.simulate_mouse_move(
            end,
            Some(gpui::MouseButton::Left),
            gpui::Modifiers::default(),
        );
        cx.simulate_mouse_up(end, gpui::MouseButton::Left, gpui::Modifiers::default());
        cx.run_until_parked();
        let expected: Vec<_> = original.into_iter().rev().collect();
        navigator.update_in(&mut cx, |navigator, window, cx| {
            assert!(
                navigator
                    .projects
                    .iter()
                    .map(ProjectEntry::id)
                    .eq(expected.iter().cloned())
            );
            navigator.refresh(window, cx);
        });
        cx.run_until_parked();
        let state = navigator.read_with(&cx, |navigator, cx| {
            assert!(
                navigator
                    .projects
                    .iter()
                    .map(ProjectEntry::id)
                    .eq(expected.iter().cloned())
            );
            navigator.serialized_state(cx).unwrap()
        });
        let restored = cx.update(|window, cx| {
            cx.new(|cx| WorktreeNavigator::new(multi_workspace.clone(), window, cx))
        });
        restored.update_in(&mut cx, |navigator, window, cx| {
            navigator.restore_serialized_state(&state, window, cx)
        });
        cx.run_until_parked();
        restored.read_with(&cx, |navigator, _| {
            assert!(
                navigator
                    .projects
                    .iter()
                    .map(ProjectEntry::id)
                    .eq(expected.iter().cloned())
            );
            assert!(
                expected
                    .iter()
                    .all(|id| navigator.collapsed_projects.contains(id))
            );
        });
        multi_workspace.read_with(&cx, |multi_workspace, _| {
            assert_eq!(multi_workspace.workspace(), &workspace_b);
            assert_eq!(multi_workspace.workspaces().count(), 2);
        });
    }

    #[gpui::test]
    async fn dragged_worktree_order_survives_refresh_and_restoration(cx: &mut TestAppContext) {
        let (_fs, multi_workspace, navigator, workspace_a, _workspace_b, mut cx) = setup(cx).await;
        let (_repository, linked) = create_linked_worktree(&workspace_a, &mut cx).await;
        let main = PathBuf::from(path!("/project-a"));
        let project_index = navigator.read_with(&cx, |navigator, _| {
            navigator
                .projects
                .iter()
                .position(|project| {
                    project
                        .worktrees
                        .iter()
                        .any(|worktree| worktree.path == linked)
                })
                .unwrap()
        });
        let selectors = [
            ["navigator-worktree-0-0", "navigator-worktree-0-1"],
            ["navigator-worktree-1-0", "navigator-worktree-1-1"],
        ];
        for (from, to, expected) in [
            (1, 0, vec![linked.clone(), main.clone()]),
            (0, 1, vec![main.clone(), linked.clone()]),
            (1, 0, vec![linked.clone(), main.clone()]),
        ] {
            let start = cx
                .debug_bounds(selectors[project_index][from])
                .expect("source row")
                .center();
            let end = cx
                .debug_bounds(selectors[project_index][to])
                .expect("target row")
                .center();
            cx.simulate_mouse_down(start, gpui::MouseButton::Left, gpui::Modifiers::default());
            cx.simulate_mouse_move(
                start + gpui::point(px(0.), px(8.)),
                Some(gpui::MouseButton::Left),
                gpui::Modifiers::default(),
            );
            cx.simulate_mouse_move(
                end,
                Some(gpui::MouseButton::Left),
                gpui::Modifiers::default(),
            );
            cx.simulate_mouse_up(end, gpui::MouseButton::Left, gpui::Modifiers::default());
            cx.run_until_parked();
            navigator.read_with(&cx, |navigator, _| {
                assert_eq!(
                    navigator
                        .worktree_rows(&navigator.projects[project_index])
                        .into_iter()
                        .map(|row| row.path)
                        .collect::<Vec<_>>(),
                    expected
                );
            });
        }
        navigator.update_in(&mut cx, |navigator, window, cx| {
            navigator.refresh(window, cx)
        });
        cx.run_until_parked();
        let state =
            navigator.read_with(&cx, |navigator, cx| navigator.serialized_state(cx).unwrap());
        let restored = cx.update(|window, cx| {
            cx.new(|cx| WorktreeNavigator::new(multi_workspace.clone(), window, cx))
        });
        restored.update_in(&mut cx, |navigator, window, cx| {
            navigator.restore_serialized_state(&state, window, cx)
        });
        cx.run_until_parked();
        restored.read_with(&cx, |navigator, _| {
            let project = navigator
                .projects
                .iter()
                .find(|project| {
                    project
                        .worktrees
                        .iter()
                        .any(|worktree| worktree.path == linked)
                })
                .unwrap();
            assert_eq!(
                navigator
                    .worktree_rows(project)
                    .into_iter()
                    .map(|row| row.path)
                    .collect::<Vec<_>>(),
                vec![linked, main]
            );
        });
    }

    #[gpui::test]
    async fn pinned_order_and_removed_entries_survive_sidebar_restoration(cx: &mut TestAppContext) {
        let (fs, multi_workspace, navigator, workspace_a, _workspace_b, mut cx) = setup(cx).await;
        let (_repository, path) = create_linked_worktree(&workspace_a, &mut cx).await;
        navigator.update(&mut cx, |navigator, cx| {
            navigator.toggle_pin(path.clone(), cx);
            let project = navigator
                .projects
                .iter()
                .find(|project| {
                    project
                        .worktrees
                        .iter()
                        .any(|worktree| worktree.path == path)
                })
                .unwrap();
            assert_eq!(navigator.worktree_rows(project).first().unwrap().path, path);
            let id = project.id();
            navigator.remove_worktree_entry(PathBuf::from(path!("/project-a")), cx);
            navigator.remove_project_entry(id, cx);
        });
        let state =
            navigator.read_with(&cx, |navigator, cx| navigator.serialized_state(cx).unwrap());
        let restored = cx.update(|window, cx| {
            cx.new(|cx| WorktreeNavigator::new(multi_workspace.clone(), window, cx))
        });
        restored.update_in(&mut cx, |navigator, window, cx| {
            navigator.restore_serialized_state(&state, window, cx)
        });
        cx.run_until_parked();
        restored.update(&mut cx, |navigator, cx| {
            let project = navigator
                .projects
                .iter()
                .find(|project| {
                    project
                        .worktrees
                        .iter()
                        .any(|worktree| worktree.path == path)
                })
                .unwrap();
            assert!(navigator.hidden_projects.contains(&project.id()));
            let rows = navigator.worktree_rows(project);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows.first().unwrap().path, path);
            navigator.restore_removed_entries(cx);
            let project = navigator
                .projects
                .iter()
                .find(|project| {
                    project
                        .worktrees
                        .iter()
                        .any(|worktree| worktree.path == path)
                })
                .unwrap();
            assert!(!navigator.hidden_projects.contains(&project.id()));
            assert_eq!(navigator.worktree_rows(project).len(), 2);
            assert_eq!(navigator.worktree_rows(project).first().unwrap().path, path);
        });
        multi_workspace.read_with(&cx, |workspace, _| {
            assert_eq!(workspace.workspaces().count(), 2)
        });
        assert!(
            fs.metadata(Path::new(path!("/project-a")))
                .await
                .unwrap()
                .is_some()
        );
        assert!(fs.metadata(&path).await.unwrap().is_some());
    }

    #[gpui::test]
    async fn removed_saved_folder_stays_hidden_when_repository_is_discovered(
        cx: &mut TestAppContext,
    ) {
        let (_fs, _multi_workspace, navigator, _workspace_a, _workspace_b, mut cx) =
            setup(cx).await;
        navigator.update(&mut cx, |navigator, cx| {
            navigator.remove_project_entry(
                NavigatorProjectId::Folders(vec![PathBuf::from(path!("/project-a"))]),
                cx,
            );
            let project = navigator
                .projects
                .iter()
                .find(|project| project_label(project).as_ref() == "project-a")
                .unwrap();
            assert!(navigator.is_project_hidden(project));
        });
        navigator.update_in(&mut cx, |navigator, window, cx| {
            navigator.select_path(PathBuf::from(path!("/project-a")), window, cx)
        });
        cx.run_until_parked();
        navigator.read_with(&cx, |navigator, _| {
            let project = navigator
                .projects
                .iter()
                .find(|project| project_label(project).as_ref() == "project-a")
                .unwrap();
            assert!(
                !navigator.is_project_hidden(project),
                "adding the folder again restores its repository entry"
            );
        });
    }

    #[gpui::test]
    async fn deleting_requires_confirmation_and_cancel_keeps_worktree(cx: &mut TestAppContext) {
        let (fs, _multi_workspace, navigator, workspace_a, _workspace_b, mut cx) = setup(cx).await;
        let (_repository, path) = create_linked_worktree(&workspace_a, &mut cx).await;
        navigator.update_in(&mut cx, |navigator, window, cx| {
            navigator.delete_worktree(path.clone(), window, cx);
            navigator.delete_worktree(path.clone(), window, cx);
        });
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        assert!(fs.metadata(&path).await.unwrap().is_some());
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        assert!(
            !cx.has_pending_prompt(),
            "duplicate clicks must share a confirmation"
        );
        assert!(fs.metadata(&path).await.unwrap().is_some());
        navigator.read_with(&cx, |navigator, _| {
            assert!(navigator.deleting_paths.is_empty())
        });
    }

    #[gpui::test]
    async fn confirmed_deletion_closes_visited_workspace_and_removes_folder(
        cx: &mut TestAppContext,
    ) {
        let (fs, multi_workspace, navigator, workspace_a, _workspace_b, mut cx) = setup(cx).await;
        let (repository, path) = create_linked_worktree(&workspace_a, &mut cx).await;
        navigator.update_in(&mut cx, |navigator, window, cx| {
            navigator.toggle_pin(path.clone(), cx);
            navigator.select_path(path.clone(), window, cx);
        });
        cx.run_until_parked();
        multi_workspace.read_with(&cx, |workspace, _| {
            assert_eq!(workspace.workspaces().count(), 3)
        });
        navigator.update_in(&mut cx, |navigator, window, cx| {
            navigator.delete_worktree(path.clone(), window, cx)
        });
        cx.simulate_prompt_answer("Delete worktree");
        cx.run_until_parked();
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        assert!(fs.metadata(&path).await.unwrap().is_none());
        let worktrees = repository
            .update(&mut cx, |repository, _| repository.worktrees())
            .await
            .unwrap()
            .unwrap();
        assert!(!worktrees.iter().any(|worktree| worktree.path == path));
        multi_workspace.read_with(&cx, |workspace, cx| {
            assert_eq!(workspace.workspaces().count(), 2);
            assert!(
                !workspace
                    .workspace()
                    .read(cx)
                    .root_paths(cx)
                    .iter()
                    .any(|root| root.as_ref() == path.as_path())
            );
        });
        navigator.read_with(&cx, |navigator, _| {
            assert!(navigator.error.is_none(), "{:?}", navigator.error);
            assert!(!navigator.pinned_worktrees.contains(&path));
            assert!(navigator.deleting_paths.is_empty());
        });
    }

    #[gpui::test]
    async fn deleting_dirty_worktree_reports_error_and_preserves_files(cx: &mut TestAppContext) {
        let (fs, _multi_workspace, navigator, workspace_a, _workspace_b, mut cx) = setup(cx).await;
        let (_repository, path) = create_linked_worktree(&workspace_a, &mut cx).await;
        fs.with_git_state(Path::new(path!("/project-a/.git")), false, |state| {
            state.worktrees_requiring_force_delete.insert(path.clone());
        })
        .unwrap();
        navigator.update_in(&mut cx, |navigator, window, cx| {
            navigator.delete_worktree(path.clone(), window, cx)
        });
        cx.simulate_prompt_answer("Delete worktree");
        cx.run_until_parked();
        assert!(fs.metadata(&path).await.unwrap().is_some());
        navigator.read_with(&cx, |navigator, _| {
            assert!(
                navigator
                    .error
                    .as_ref()
                    .is_some_and(|error| error.contains("modified or untracked"))
            );
            assert!(navigator.deleting_paths.is_empty());
            assert!(navigator.projects.iter().any(|project| {
                project
                    .worktrees
                    .iter()
                    .any(|worktree| worktree.path == path)
            }));
        });
    }

    #[gpui::test]
    async fn main_checkout_cannot_be_deleted(cx: &mut TestAppContext) {
        let (fs, _multi_workspace, navigator, _workspace_a, _workspace_b, mut cx) = setup(cx).await;
        navigator.update_in(&mut cx, |navigator, window, cx| {
            navigator.delete_worktree(PathBuf::from(path!("/project-a")), window, cx)
        });
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt());
        assert!(
            fs.metadata(Path::new(path!("/project-a")))
                .await
                .unwrap()
                .is_some()
        );
        navigator.read_with(&cx, |navigator, _| {
            assert!(
                navigator
                    .error
                    .as_ref()
                    .is_some_and(|error| error.contains("main checkout is protected"))
            )
        });
    }

    #[gpui::test]
    async fn multiple_workspace_layouts_share_one_repository_entry(cx: &mut TestAppContext) {
        let (fs, multi_workspace, navigator, workspace_a, _workspace_b, mut cx) = setup(cx).await;
        fs.insert_tree(
            path!("/agent-context"),
            json!({"notes.txt": "agent context"}),
        )
        .await;
        let project = Project::test(
            fs,
            [
                Path::new(path!("/project-a")),
                Path::new(path!("/agent-context")),
            ],
            &mut cx,
        )
        .await;
        let additional_workspace = multi_workspace.update_in(&mut cx, |mw, window, cx| {
            mw.test_add_workspace(project, window, cx)
        });
        cx.run_until_parked();
        multi_workspace.read_with(&cx, |mw, _| assert_eq!(mw.workspaces().count(), 3));
        navigator.read_with(&cx, |nav, _| {
            assert_eq!(nav.projects.len(), 2, "one entry per Git repository");
            assert_eq!(
                nav.projects
                    .iter()
                    .flat_map(|project| &project.worktrees)
                    .filter(|worktree| worktree.path == Path::new(path!("/project-a")))
                    .count(),
                1,
                "the same worktree should only appear once"
            );
        });
        let before =
            worktree_queries(&workspace_a, &cx) + worktree_queries(&additional_workspace, &cx);
        navigator.update_in(&mut cx, |nav, window, cx| {
            nav.refresh_from_git(window, cx);
        });
        cx.run_until_parked();
        let after =
            worktree_queries(&workspace_a, &cx) + worktree_queries(&additional_workspace, &cx);
        assert_eq!(after, before + 1, "query each shared repository only once");
        navigator.read_with(&cx, |nav, _| assert_eq!(nav.projects.len(), 2));
        multi_workspace.read_with(&cx, |mw, _| assert_eq!(mw.workspaces().count(), 3));
    }

    #[gpui::test]
    async fn separate_clones_with_the_same_name_remain_separate(cx: &mut TestAppContext) {
        let (fs, multi_workspace, navigator, _workspace_a, _workspace_b, mut cx) = setup(cx).await;
        fs.insert_tree(
            path!("/another/project-a"),
            json!({".git": {}, "a.txt": "a different repository"}),
        )
        .await;
        let project = Project::test(fs, [Path::new(path!("/another/project-a"))], &mut cx).await;
        multi_workspace.update_in(&mut cx, |mw, window, cx| {
            mw.test_add_workspace(project, window, cx)
        });
        cx.run_until_parked();
        navigator.read_with(&cx, |nav, _| {
            assert_eq!(nav.projects.len(), 3);
            for path in [path!("/project-a"), path!("/another/project-a")] {
                assert_eq!(
                    nav.projects
                        .iter()
                        .flat_map(|project| &project.worktrees)
                        .filter(|worktree| worktree.path == Path::new(path))
                        .count(),
                    1
                );
            }
        });
    }

    #[gpui::test]
    async fn switching_does_not_enqueue_worktree_queries(cx: &mut TestAppContext) {
        let (_fs, _multi_workspace, navigator, workspace_a, workspace_b, mut cx) = setup(cx).await;
        let before = (
            worktree_queries(&workspace_a, &cx),
            worktree_queries(&workspace_b, &cx),
        );
        for _ in 0..10 {
            for path in [path!("/project-a"), path!("/project-b")] {
                navigator.update_in(&mut cx, |nav, window, cx| {
                    nav.select_path(path.into(), window, cx)
                });
                cx.run_until_parked();
            }
        }
        let after = (
            worktree_queries(&workspace_a, &cx),
            worktree_queries(&workspace_b, &cx),
        );
        assert_eq!(after, before, "switching should reuse Git store snapshots");
    }

    #[gpui::test]
    async fn repeated_manual_refresh_is_coalesced(cx: &mut TestAppContext) {
        let (_fs, _multi_workspace, navigator, workspace_a, workspace_b, mut cx) = setup(cx).await;
        let before = (
            worktree_queries(&workspace_a, &cx),
            worktree_queries(&workspace_b, &cx),
        );
        navigator.update_in(&mut cx, |nav, window, cx| {
            for _ in 0..10 {
                nav.refresh_from_git(window, cx);
            }
        });
        cx.run_until_parked();
        let after = (
            worktree_queries(&workspace_a, &cx),
            worktree_queries(&workspace_b, &cx),
        );
        assert_eq!(after, (before.0 + 1, before.1 + 1));
    }

    async fn setup(
        cx: &mut TestAppContext,
    ) -> (
        Arc<FakeFs>,
        Entity<MultiWorkspace>,
        Entity<WorktreeNavigator>,
        Entity<Workspace>,
        Entity<Workspace>,
        VisualTestContext,
    ) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.worktree_navigator = Some(true);
                });
            });
            DisableAiSettings::register(cx);
            DisableAiSettings::override_global(DisableAiSettings { disable_ai: true }, cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::init(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project-a"),
            json!({".git": {}, "a.txt": "changed a\n"}),
        )
        .await;
        fs.insert_tree(
            path!("/project-b"),
            json!({".git": {}, "b.txt": "changed b\n"}),
        )
        .await;
        for (root, name) in [
            (path!("/project-a"), "a.txt"),
            (path!("/project-b"), "b.txt"),
        ] {
            fs.set_head_and_index_for_repo(
                &Path::new(root).join(".git"),
                &[(name, "before\n".into())],
            );
            fs.set_status_for_repo(
                &Path::new(root).join(".git"),
                &[(name, git::status::StatusCode::Modified.worktree())],
            );
        }
        let project_a = Project::test(fs.clone(), [Path::new(path!("/project-a"))], cx).await;
        let project_b = Project::test(fs.clone(), [Path::new(path!("/project-b"))], cx).await;
        let handle = cx.add_window(|window, cx| MultiWorkspace::test_new(project_a, window, cx));
        let multi_workspace = handle.entity(cx).unwrap();
        let workspace_a = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let workspace_b = handle
            .update(cx, |mw, window, cx| {
                mw.test_add_workspace(project_b, window, cx)
            })
            .unwrap();
        let mut cx = VisualTestContext::from_window(handle.into(), cx);
        let navigator = cx.update(|window, cx| {
            cx.new(|cx| WorktreeNavigator::new(multi_workspace.clone(), window, cx))
        });
        multi_workspace.update(&mut cx, |mw, cx| {
            mw.register_sidebar(navigator.clone(), cx);
            mw.open_sidebar(cx);
        });
        cx.run_until_parked();
        (fs, multi_workspace, navigator, workspace_a, workspace_b, cx)
    }

    #[gpui::test]
    async fn switching_reuses_workspace_and_its_native_diff(cx: &mut TestAppContext) {
        let (_fs, multi_workspace, navigator, workspace_a, workspace_b, mut cx) = setup(cx).await;
        navigator.update_in(&mut cx, |nav, window, cx| {
            nav.select_path(path!("/project-a").into(), window, cx)
        });
        cx.run_until_parked();
        let diff_a = workspace_a
            .read_with(&cx, |workspace, cx| {
                workspace.item_of_type::<ProjectDiff>(cx)
            })
            .expect("native diff for A");
        diff_a.read_with(&cx, |diff, cx| {
            assert!(
                diff.excerpt_file_paths(cx)
                    .iter()
                    .any(|path| path.ends_with("a.txt"))
            );
        });
        navigator.update_in(&mut cx, |nav, window, cx| {
            nav.select_path(path!("/project-b").into(), window, cx)
        });
        cx.run_until_parked();
        multi_workspace.read_with(&cx, |mw, _| assert_eq!(mw.workspace(), &workspace_b));
        let diff_b = workspace_b
            .read_with(&cx, |workspace, cx| {
                workspace.item_of_type::<ProjectDiff>(cx)
            })
            .expect("native diff for B");
        diff_b.read_with(&cx, |diff, cx| {
            assert!(
                diff.excerpt_file_paths(cx)
                    .iter()
                    .any(|path| path.ends_with("b.txt"))
            );
        });
        navigator.update_in(&mut cx, |nav, window, cx| {
            nav.select_path(path!("/project-a").into(), window, cx)
        });
        cx.run_until_parked();
        multi_workspace.read_with(&cx, |mw, _| {
            assert_eq!(mw.workspace(), &workspace_a);
            assert_eq!(mw.workspaces().count(), 2);
        });
        workspace_a.read_with(&cx, |workspace, cx| {
            assert_eq!(workspace.item_of_type::<ProjectDiff>(cx), Some(diff_a))
        });
    }

    #[gpui::test]
    async fn latest_click_wins_and_repeated_clicks_do_not_duplicate_workspaces(
        cx: &mut TestAppContext,
    ) {
        let (_fs, multi_workspace, navigator, _workspace_a, workspace_b, mut cx) = setup(cx).await;
        navigator.update_in(&mut cx, |nav, window, cx| {
            nav.select_path(path!("/project-a").into(), window, cx);
            nav.select_path(path!("/project-b").into(), window, cx);
            nav.select_path(path!("/project-b").into(), window, cx);
        });
        cx.run_until_parked();
        multi_workspace.read_with(&cx, |mw, _| {
            assert_eq!(mw.workspace(), &workspace_b);
            assert_eq!(mw.workspaces().count(), 2);
        });
        navigator.read_with(&cx, |nav, _| {
            assert!(nav.loading_paths.is_empty());
            assert!(nav.error.is_none());
        });
    }

    #[gpui::test]
    async fn cold_worktree_load_cannot_override_a_later_selection(cx: &mut TestAppContext) {
        let (_fs, multi_workspace, navigator, workspace_a, _workspace_b, mut cx) = setup(cx).await;
        let repository = workspace_a
            .read_with(&cx, |workspace, cx| {
                workspace.project().read(cx).active_repository(cx)
            })
            .unwrap();
        let linked_path = PathBuf::from(path!("/cold-worktree"));
        repository
            .update(&mut cx, |repository, _| {
                repository.create_worktree(
                    git::repository::CreateWorktreeTarget::NewBranch {
                        branch_name: "cold-worktree".into(),
                        base_sha: None,
                    },
                    linked_path.clone(),
                )
            })
            .await
            .unwrap()
            .unwrap();
        navigator.update_in(&mut cx, |nav, window, cx| {
            nav.select_path(linked_path.clone(), window, cx);
            nav.select_path(path!("/project-a").into(), window, cx);
        });
        cx.run_until_parked();
        navigator.read_with(&cx, |nav, _| {
            assert!(
                nav.loading_paths.is_empty(),
                "unfinished loads: {:?}",
                nav.loading_paths
            );
            assert!(nav.error.is_none(), "open error: {:?}", nav.error);
        });
        let loaded = multi_workspace.read_with(&cx, |mw, cx| {
            assert_eq!(mw.workspace(), &workspace_a);
            assert_eq!(mw.workspaces().count(), 3);
            mw.workspace_for_paths(&PathList::new(std::slice::from_ref(&linked_path)), None, cx)
                .expect("cold worktree opened in background")
        });
        navigator.update_in(&mut cx, |nav, window, cx| {
            nav.select_path(linked_path, window, cx)
        });
        cx.run_until_parked();
        multi_workspace.read_with(&cx, |mw, cx| {
            assert_eq!(mw.workspace(), &loaded);
            assert_eq!(mw.workspaces().count(), 3);
            assert_eq!(
                loaded.read(cx).project_group_key(cx),
                workspace_a.read(cx).project_group_key(cx)
            );
        });
    }

    #[gpui::test]
    async fn open_worktrees_reopen_in_the_background_after_restoration(cx: &mut TestAppContext) {
        let (_fs, multi_workspace, navigator, workspace_a, workspace_b, mut cx) = setup(cx).await;
        let (_repository, linked_path) = create_linked_worktree(&workspace_a, &mut cx).await;
        let state =
            navigator.read_with(&cx, |navigator, cx| navigator.serialized_state(cx).unwrap());
        let mut state = serde_json::from_str::<SerializedNavigator>(&state).unwrap();
        assert!(
            state
                .open_workspaces
                .contains(&vec![PathBuf::from(path!("/project-a"))])
        );
        assert!(
            state
                .open_workspaces
                .contains(&vec![PathBuf::from(path!("/project-b"))])
        );
        state
            .open_workspaces
            .push(vec![PathBuf::from(path!("/missing"))]);
        state.open_workspaces.push(vec![linked_path.clone()]);
        let state = serde_json::to_string(&state).unwrap();

        let restored = cx.update(|window, cx| {
            cx.new(|cx| WorktreeNavigator::new(multi_workspace.clone(), window, cx))
        });
        restored.update_in(&mut cx, |navigator, window, cx| {
            navigator.restore_serialized_state(&state, window, cx)
        });
        cx.run_until_parked();

        restored.read_with(&cx, |navigator, _| {
            assert!(navigator.restoring_workspaces.is_empty());
            assert!(
                navigator
                    .open_workspaces
                    .contains(&vec![linked_path.clone()])
            );
        });
        multi_workspace.read_with(&cx, |multi_workspace, cx| {
            assert_eq!(multi_workspace.workspace(), &workspace_b);
            assert_eq!(multi_workspace.workspaces().count(), 3);
            assert!(
                multi_workspace
                    .workspace_for_paths(
                        &PathList::new(std::slice::from_ref(&linked_path)),
                        None,
                        cx
                    )
                    .is_some()
            );
        });
    }

    #[gpui::test]
    async fn missing_worktree_keeps_current_workspace_and_reports_error(cx: &mut TestAppContext) {
        let (_fs, multi_workspace, navigator, _workspace_a, workspace_b, mut cx) = setup(cx).await;
        navigator.update_in(&mut cx, |nav, window, cx| {
            nav.select_path(path!("/missing").into(), window, cx)
        });
        cx.run_until_parked();
        multi_workspace.read_with(&cx, |mw, _| {
            assert_eq!(mw.workspace(), &workspace_b);
            assert_eq!(mw.workspaces().count(), 2);
        });
        navigator.read_with(&cx, |nav, _| {
            assert!(
                nav.error
                    .as_ref()
                    .is_some_and(|error| error.contains("no longer exists"))
            )
        });
    }

    #[gpui::test]
    async fn linked_worktree_rows_show_their_git_status(cx: &mut TestAppContext) {
        let (fs, _multi_workspace, navigator, workspace_a, _workspace_b, mut cx) = setup(cx).await;
        let (_repository, linked_path) = create_linked_worktree(&workspace_a, &mut cx).await;
        let linked_status = WorktreeStatus {
            changed_files: 2,
            upstream: Some(UpstreamTrackingStatus {
                ahead: 1,
                behind: 3,
            }),
        };
        fs.with_git_state(Path::new(path!("/project-a/.git")), false, |state| {
            state
                .worktree_statuses
                .insert(linked_path.clone(), linked_status);
        })
        .unwrap();
        navigator.update(&mut cx, |navigator, cx| {
            navigator.schedule_status_refresh(cx)
        });
        cx.executor().advance_clock(STATUS_REFRESH_DEBOUNCE);
        cx.run_until_parked();
        navigator.read_with(&cx, |navigator, _| {
            assert_eq!(
                navigator.worktree_statuses.get(&linked_path),
                Some(&linked_status)
            );
            assert_eq!(
                navigator
                    .worktree_statuses
                    .get(Path::new(path!("/project-a"))),
                Some(&WorktreeStatus::default())
            );
        });
        assert_eq!(
            status_description(linked_status),
            "2 changed files, 1 ahead and 3 behind upstream"
        );
    }

    #[gpui::test]
    async fn discovers_linked_worktrees_without_opening_them(cx: &mut TestAppContext) {
        let (_fs, multi_workspace, navigator, workspace_a, _workspace_b, mut cx) = setup(cx).await;
        let repository = workspace_a
            .read_with(&cx, |workspace, cx| {
                workspace.project().read(cx).active_repository(cx)
            })
            .unwrap();
        let linked_path = PathBuf::from(path!("/linked-a"));
        let create = repository.update(&mut cx, |repository, _| {
            repository.create_worktree(
                git::repository::CreateWorktreeTarget::NewBranch {
                    branch_name: "linked".into(),
                    base_sha: None,
                },
                linked_path.clone(),
            )
        });
        create.await.unwrap().unwrap();
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        navigator.read_with(&cx, |nav, _| {
            assert!(nav.projects.iter().any(|project| {
                project
                    .worktrees
                    .iter()
                    .any(|worktree| worktree.path == linked_path)
            }))
        });
        multi_workspace.read_with(&cx, |mw, _| assert_eq!(mw.workspaces().count(), 2));
        let remove = repository.update(&mut cx, |repository, _| {
            repository.remove_worktree(linked_path.clone(), true)
        });
        remove.await.unwrap().unwrap();
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        navigator.read_with(&cx, |nav, _| {
            assert!(!nav.projects.iter().any(|project| {
                project
                    .worktrees
                    .iter()
                    .any(|worktree| worktree.path == linked_path)
            }))
        });
    }
}
