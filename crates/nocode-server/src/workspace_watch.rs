//! 工作区文件监听（原版 fileWatcherService + useGitAutoRefresh）：外部改了文件、在终端里跑了 git，
//! 文件树、Git 面板和预览跟着刷新，文件搜索的缓存跟着作废。
//!
//! 一个工作区一个 watcher，连接用 `workspace.watch {workspace}` / `workspace.unwatch {workspace}` 开关，
//! 没有连接在看就停掉；连接断开时放掉它开的全部。一条连接同一时间只看一个工作区（界面只显示一个），
//! 订阅新的就放掉原来的：桌面端整个应用共用一条连接，页面重新加载后不会留下没人退订的监听。事件先过忽略规则，150 ms 防抖、最长等 1 秒，
//! 合并成一条 `workspace.changed {workspace}` 发给在看的连接（`workspace` 是那条连接自己传来的写法）。
//!
//! 照原版：macOS、Windows 递归监听工作区；Linux 上递归 inotify 太慢，只看根目录这一层，
//! 子目录里的改动靠工具结束后的刷新兜底（`workspace.watch` 回 `recursive`）。
//! git 目录不在监听范围里时（Linux，或者 linked worktree）另外递归监听，只认会改变状态的文件。

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use nocode_protocol::{Envelope, ErrorCode, Request, Response, RpcError};
use notify::event::{AccessKind, AccessMode, ModifyKind};
use notify::{EventKind, RecursiveMode, Watcher as _};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{mpsc, Notify};

use crate::git::{repository_dirs, OPERATION_MARKERS};
use crate::workspace_fs::{invalidate, resolve_allowed, skip_dir};
use crate::AppState;

/// 最后一个事件之后安静这么久才发通知（原版 DEBOUNCE_MS）。
const DEBOUNCE: Duration = Duration::from_millis(150);
/// 一直有事件时最多等这么久也要发一次（原版 MAX_WAIT_MS）。
const MAX_WAIT: Duration = Duration::from_secs(1);
const NOTIF_CHANGED: &str = "workspace.changed";
/// Linux 上不递归监听工作区（原版 buildGitAutoRefreshWatchPaths）。
const RECURSIVE_ROOT: bool = !cfg!(target_os = "linux");

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

struct Subscriber {
    /// 连接传来的工作区写法：通知原样带回，前端拿它比对当前工作区。
    workspace: String,
    outbound: mpsc::Sender<Envelope>,
}

struct Watched {
    /// 连接 id → 订阅。
    subscribers: HashMap<u64, Subscriber>,
    /// drop 即停止监听。
    _watcher: notify::RecommendedWatcher,
    debounce: tokio::task::JoinHandle<()>,
}

impl Drop for Watched {
    fn drop(&mut self) {
        self.debounce.abort();
    }
}

/// 所有在监听的工作区，按 canonical 路径。
#[derive(Default)]
pub(crate) struct Watchers {
    map: Mutex<HashMap<PathBuf, Watched>>,
}

impl Watchers {
    /// 搜索缓存只有递归监听着才能等事件来作废，否则还得按时间过期。
    pub(crate) fn watching_recursively(&self, root: &Path) -> bool {
        RECURSIVE_ROOT && lock(&self.map).contains_key(root)
    }

    /// 这条连接改看 `root`，原来看的别的工作区放掉。
    async fn subscribe(
        self: &Arc<Self>,
        root: PathBuf,
        client: u64,
        subscriber: Subscriber,
    ) -> Result<(), String> {
        self.release(client, |watched, _| watched != root);
        {
            let mut map = lock(&self.map);
            if let Some(watched) = map.get_mut(&root) {
                watched.subscribers.insert(client, subscriber);
                return Ok(());
            }
        }
        let filter = EventFilter::new(root.clone(), repository_dirs(&root).await);
        let mut watched = self.start(root.clone(), filter)?;
        let raced = {
            let mut map = lock(&self.map);
            match map.get_mut(&root) {
                // 等 git 的时候别的连接先开了：用它的
                Some(existing) => {
                    existing.subscribers.insert(client, subscriber);
                    Some(watched)
                }
                None => {
                    watched.subscribers.insert(client, subscriber);
                    map.insert(root.clone(), watched);
                    None
                }
            }
        };
        drop(raced);
        // 没监听的时候攒下的搜索缓存可能已经过时
        invalidate(&root);
        Ok(())
    }

    fn start(self: &Arc<Self>, root: PathBuf, filter: EventFilter) -> Result<Watched, String> {
        let wake = Arc::new(Notify::new());
        let extra = filter.extra_dirs();
        let handler = {
            let wake = wake.clone();
            move |event: notify::Result<notify::Event>| {
                if filter.relevant(&event) {
                    wake.notify_one();
                }
            }
        };
        let mut watcher = notify::recommended_watcher(handler).map_err(|e| e.to_string())?;
        let mode = if RECURSIVE_ROOT {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };
        watcher.watch(&root, mode).map_err(|e| e.to_string())?;
        for dir in extra {
            // 看不了 git 目录不影响文件树
            if let Err(error) = watcher.watch(&dir, RecursiveMode::Recursive) {
                tracing::debug!(%error, dir = %dir.display(), "git directory not watched");
            }
        }
        let watchers = Arc::downgrade(self);
        let debounce = tokio::spawn(debounce(wake, DEBOUNCE, MAX_WAIT, move || {
            if let Some(watchers) = watchers.upgrade() {
                watchers.flush(&root);
            }
        }));
        Ok(Watched {
            subscribers: HashMap::new(),
            _watcher: watcher,
            debounce,
        })
    }

    fn flush(&self, root: &Path) {
        invalidate(root);
        let map = lock(&self.map);
        let Some(watched) = map.get(root) else {
            return;
        };
        for subscriber in watched.subscribers.values() {
            let params = json!({ "workspace": subscriber.workspace });
            // 连接读不过来就丢这一条，下一次改动它还会收到
            let _ = subscriber
                .outbound
                .try_send(Envelope::notification(NOTIF_CHANGED, params));
        }
    }

    /// 去掉这条连接满足条件（工作区路径、它传来的写法）的订阅；没人看的工作区停止监听
    /// （在锁外停：FSEvents 要等它的线程退出）。
    fn release(&self, client: u64, matches: impl Fn(&Path, &str) -> bool) {
        let stopped: Vec<Watched> = {
            let mut map = lock(&self.map);
            let mut idle = Vec::new();
            for (root, watched) in map.iter_mut() {
                if watched
                    .subscribers
                    .get(&client)
                    .is_some_and(|subscriber| matches(root, &subscriber.workspace))
                {
                    watched.subscribers.remove(&client);
                    if watched.subscribers.is_empty() {
                        idle.push(root.clone());
                    }
                }
            }
            idle.iter().filter_map(|root| map.remove(root)).collect()
        };
        drop(stopped);
    }
}

/// 事件来了先等安静 `quiet`；一直有事件也最多等 `max`，然后 `flush` 一次（原版 scheduleChange）。
async fn debounce(wake: Arc<Notify>, quiet: Duration, max: Duration, flush: impl Fn()) {
    loop {
        wake.notified().await;
        let start = tokio::time::Instant::now();
        let mut deadline = start + quiet;
        loop {
            tokio::select! {
                () = wake.notified() => deadline = tokio::time::Instant::now() + quiet,
                () = tokio::time::sleep_until(deadline.min(start + max)) => break,
            }
        }
        flush();
    }
}

/// 根目录的 `.gitignore`、`info/exclude` 和全局忽略文件。子目录里的 `.gitignore` 不看：
/// 多刷新一次没关系，漏掉改动才麻烦。`.nocodeignore` 也不看，它挡不住 Git 面板里的文件。
struct Ignores {
    local: Gitignore,
    global: Gitignore,
}

impl Ignores {
    fn load(root: &Path, common_dir: &Path) -> Self {
        let mut builder = GitignoreBuilder::new(root);
        // 后加的优先：.gitignore 盖过 info/exclude。文件不在就跳过
        let _ = builder.add(common_dir.join("info").join("exclude"));
        let _ = builder.add(root.join(".gitignore"));
        Self {
            local: builder.build().unwrap_or_else(|_| Gitignore::empty()),
            global: GitignoreBuilder::new(root).build_global().0,
        }
    }

    /// `rel` 相对工作区根目录。
    fn ignored(&self, rel: &Path, is_dir: bool) -> bool {
        match self.local.matched_path_or_any_parents(rel, is_dir) {
            ignore::Match::Ignore(_) => true,
            ignore::Match::Whitelist(_) => false,
            ignore::Match::None => self
                .global
                .matched_path_or_any_parents(rel, is_dir)
                .is_ignore(),
        }
    }
}

/// 判断事件要不要刷新。在 notify 的线程上跑，只做路径比较和少量 stat。
struct EventFilter {
    root: PathBuf,
    /// HEAD、index、进行中操作的标记所在；不是仓库时取根目录下的 `.git`，之后 `git init` 也认得出来。
    git_dir: PathBuf,
    /// refs、packed-refs、info/exclude 所在；普通仓库和 git_dir 相同。
    common_dir: PathBuf,
    ignores: Mutex<Ignores>,
}

impl EventFilter {
    fn new(root: PathBuf, dirs: Option<(PathBuf, PathBuf)>) -> Self {
        // 事件报的是真实路径
        let canonical = |path: PathBuf| path.canonicalize().unwrap_or(path);
        let (git_dir, common_dir) = match dirs {
            Some((git_dir, common_dir)) => (canonical(git_dir), canonical(common_dir)),
            None => (root.join(".git"), root.join(".git")),
        };
        let ignores = Mutex::new(Ignores::load(&root, &common_dir));
        Self {
            root,
            git_dir,
            common_dir,
            ignores,
        }
    }

    /// 根目录的监听覆盖不到、要另外递归监听的 git 目录。
    fn extra_dirs(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = Vec::new();
        // 公共目录在前：linked worktree 的 git 目录就在它下面
        for dir in [&self.common_dir, &self.git_dir] {
            let covered = (RECURSIVE_ROOT && dir.starts_with(&self.root))
                || dirs.iter().any(|watched| dir.starts_with(watched));
            if !covered && dir.is_dir() {
                dirs.push(dir.clone());
            }
        }
        dirs
    }

    fn relevant(&self, event: &notify::Result<notify::Event>) -> bool {
        let event = match event {
            Ok(event) => event,
            Err(error) => {
                // 出错了就当有改动：宁可多刷新一次
                tracing::debug!(%error, root = %self.root.display(), "file watch error");
                return true;
            }
        };
        if event.need_rescan() {
            return true;
        }
        match event.kind {
            EventKind::Access(AccessKind::Close(AccessMode::Write)) => {}
            // 读文件、只改元数据（touch、chmod）都不改内容
            EventKind::Access(_) | EventKind::Modify(ModifyKind::Metadata(_)) => return false,
            _ => {}
        }
        if event.paths.iter().any(|path| self.is_ignore_file(path)) {
            *lock(&self.ignores) = Ignores::load(&self.root, &self.common_dir);
        }
        // 不带路径的事件说不清改了哪里
        event.paths.is_empty() || event.paths.iter().any(|path| self.path_relevant(path))
    }

    fn is_ignore_file(&self, path: &Path) -> bool {
        path.strip_prefix(&self.root)
            .is_ok_and(|rel| rel == Path::new(".gitignore"))
            || path
                .strip_prefix(&self.common_dir)
                .is_ok_and(|rel| rel == Path::new("info/exclude"))
    }

    fn path_relevant(&self, path: &Path) -> bool {
        let in_git_dir = path.strip_prefix(&self.git_dir).ok();
        let in_common_dir = path.strip_prefix(&self.common_dir).ok();
        if in_git_dir.is_some() || in_common_dir.is_some() {
            return in_git_dir.is_some_and(git_state_file)
                || in_common_dir.is_some_and(common_state_file);
        }
        let Ok(rel) = path.strip_prefix(&self.root) else {
            // 不认识的路径：宁可多刷新一次
            return true;
        };
        let mut components = rel.components().peekable();
        // 根目录本身
        if components.peek().is_none() {
            return true;
        }
        while let Some(component) = components.next() {
            let Component::Normal(name) = component else {
                continue;
            };
            let name = name.to_string_lossy();
            let last = components.peek().is_none();
            if last && name == ".DS_Store" {
                return false;
            }
            if skip_dir(&name) && (!last || path.is_dir()) {
                return false;
            }
        }
        !lock(&self.ignores).ignored(rel, path.is_dir())
    }
}

/// 锁文件不算：改完会重命名成正主。
fn is_lock(rel: &Path) -> bool {
    rel.extension().is_some_and(|ext| ext == "lock")
}

/// git 目录里会改变状态的：HEAD、index、进行中操作的标记，以及 git 目录本身建了、删了。
fn git_state_file(rel: &Path) -> bool {
    let Some(first) = rel.components().next() else {
        return true;
    };
    let first = first.as_os_str();
    !is_lock(rel)
        && (first == "HEAD" || first == "index" || OPERATION_MARKERS.iter().any(|m| first == *m))
}

/// 公共目录里会改变状态的：refs、packed-refs、info/exclude。
fn common_state_file(rel: &Path) -> bool {
    !is_lock(rel)
        && (rel.starts_with("refs")
            || rel == Path::new("packed-refs")
            || rel == Path::new("info/exclude"))
}

#[derive(Deserialize)]
struct WatchParams {
    workspace: String,
}

/// 一条连接的监听端点：截下 `workspace.watch` / `workspace.unwatch`。drop 时（连接断开，
/// 或者读任务被中止）放掉这条连接开的全部监听。
pub(crate) struct WatchClient {
    id: u64,
    state: AppState,
    outbound: mpsc::Sender<Envelope>,
}

impl WatchClient {
    pub(crate) fn new(state: AppState, outbound: mpsc::Sender<Envelope>) -> Self {
        static NEXT_CLIENT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT_CLIENT.fetch_add(1, Ordering::Relaxed),
            state,
            outbound,
        }
    }

    /// 截下 `workspace.watch` / `workspace.unwatch`，其余原样交回。
    pub(crate) async fn intercept(&self, env: Envelope) -> Option<Envelope> {
        match env {
            Envelope::Request(req)
                if matches!(req.method.as_str(), "workspace.watch" | "workspace.unwatch") =>
            {
                let id = req.id.clone();
                let response = match self.handle(req).await {
                    Ok(value) => Response::ok(id, value),
                    Err(error) => Response::err(id, error),
                };
                let _ = self.outbound.send(Envelope::Response(response)).await;
                None
            }
            other => Some(other),
        }
    }

    async fn handle(&self, req: Request) -> Result<Value, RpcError> {
        let WatchParams { workspace } = serde_json::from_value(req.params)
            .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string()))?;
        if req.method == "workspace.unwatch" {
            // 按原来的写法找：目录删了、移出项目也能停
            self.state
                .watchers
                .release(self.id, |_, watched| watched == workspace);
            return Ok(json!({ "ok": true }));
        }
        let root = resolve_allowed(&self.state, &workspace).ok_or_else(|| {
            RpcError::new(
                ErrorCode::InvalidParams,
                format!("workspace not allowed: {workspace}"),
            )
        })?;
        let subscriber = Subscriber {
            workspace,
            outbound: self.outbound.clone(),
        };
        self.state
            .watchers
            .subscribe(root, self.id, subscriber)
            .await
            .map_err(RpcError::internal)?;
        Ok(json!({ "recursive": RECURSIVE_ROOT }))
    }
}

impl Drop for WatchClient {
    fn drop(&mut self) {
        self.state.watchers.release(self.id, |_, _| true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{CreateKind, DataChange, MetadataKind, RemoveKind};
    use notify::Event;
    use std::sync::atomic::AtomicUsize;

    fn write(path: &Path, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn event(kind: EventKind, path: PathBuf) -> notify::Result<Event> {
        Ok(Event::new(kind).add_path(path))
    }

    fn changed(filter: &EventFilter, path: PathBuf) -> bool {
        filter.relevant(&event(
            EventKind::Modify(ModifyKind::Data(DataChange::Content)),
            path,
        ))
    }

    #[test]
    fn workspace_events_skip_build_output_and_ignored_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write(&root.join(".gitignore"), "*.draft\n/generated/\n");
        write(&root.join("generated/out.rs"), "");
        let filter = EventFilter::new(root.clone(), None);

        assert!(changed(&filter, root.join("src/main.rs")));
        // 隐藏目录不进文件树，但 Git 面板里看得到
        assert!(changed(&filter, root.join(".github/workflows/ci.yml")));
        assert!(changed(&filter, root.clone()));
        for skipped in [
            "node_modules/x/index.js",
            "target/debug/app",
            "Pods/Lib/a.m",
            "cmake-build-debug/x.o",
            "pkg.egg-info/PKG-INFO",
            "sub/.DS_Store",
            "trace.draft",
            "generated/out.rs",
            "sub/.git/index",
        ] {
            assert!(!changed(&filter, root.join(skipped)), "{skipped}");
        }
        // 叫这个名字的文件不是目录，照常刷新
        assert!(changed(&filter, root.join("docs/build")));

        // 改了 .gitignore 立刻按新规则来
        write(&root.join(".gitignore"), "/generated/\n");
        assert!(changed(&filter, root.join(".gitignore")));
        assert!(changed(&filter, root.join("trace.draft")));
    }

    #[test]
    fn reads_and_metadata_changes_do_not_count() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let filter = EventFilter::new(root.clone(), None);
        let file = root.join("a.rs");
        let kinds = [
            (EventKind::Access(AccessKind::Read), false),
            (EventKind::Access(AccessKind::Open(AccessMode::Any)), false),
            (
                EventKind::Access(AccessKind::Close(AccessMode::Read)),
                false,
            ),
            (
                EventKind::Modify(ModifyKind::Metadata(MetadataKind::WriteTime)),
                false,
            ),
            (
                EventKind::Access(AccessKind::Close(AccessMode::Write)),
                true,
            ),
            (EventKind::Create(CreateKind::File), true),
            (EventKind::Remove(RemoveKind::Any), true),
            (EventKind::Any, true),
        ];
        for (kind, expected) in kinds {
            assert_eq!(
                filter.relevant(&event(kind, file.clone())),
                expected,
                "{kind:?}"
            );
        }
        // 出错、要求重扫、没有路径、不认识的路径都刷新
        assert!(filter.relevant(&Err(notify::Error::generic("boom"))));
        assert!(filter.relevant(&Ok(
            Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan)
        )));
        assert!(filter.relevant(&Ok(Event::new(EventKind::Create(CreateKind::Any)))));
        assert!(changed(&filter, PathBuf::from("/somewhere/else.rs")));
    }

    #[test]
    fn git_events_count_only_for_state_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let git = root.join(".git");
        let filter = EventFilter::new(root.clone(), Some((git.clone(), git.clone())));
        for (path, expected) in [
            ("HEAD", true),
            ("index", true),
            ("index.lock", false),
            ("packed-refs", true),
            ("refs/heads/main", true),
            ("refs/heads/main.lock", false),
            ("refs/stash", true),
            ("MERGE_HEAD", true),
            ("rebase-merge/done", true),
            ("info/exclude", true),
            ("objects/ab/cdef", false),
            ("logs/HEAD", false),
            ("FETCH_HEAD", false),
            ("config", false),
        ] {
            assert_eq!(changed(&filter, git.join(path)), expected, "{path}");
        }
        // git init：git 目录本身出现
        assert!(changed(&filter, git.clone()));
    }

    #[test]
    fn linked_worktrees_watch_their_own_git_dir_and_the_shared_refs() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("wt");
        let common = base.join("main/.git");
        let git_dir = common.join("worktrees/wt");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&git_dir).unwrap();
        let filter = EventFilter::new(root.clone(), Some((git_dir.clone(), common.clone())));

        assert!(changed(&filter, git_dir.join("HEAD")));
        assert!(changed(&filter, git_dir.join("index")));
        assert!(changed(&filter, common.join("refs/heads/feature")));
        // 主工作区、别的 worktree 的 HEAD 和 index 与它无关
        assert!(!changed(&filter, common.join("HEAD")));
        assert!(!changed(&filter, common.join("index")));
        assert!(!changed(&filter, common.join("worktrees/other/index")));
        // git 目录在工作区外：另外监听公共目录，它已经包含 worktree 自己的 git 目录
        assert_eq!(filter.extra_dirs(), vec![common]);

        // 普通仓库的 .git 在工作区里，递归监听根目录就够了
        let plain = base.join("plain");
        std::fs::create_dir_all(plain.join(".git")).unwrap();
        let git = plain.join(".git");
        let filter = EventFilter::new(plain.clone(), Some((git.clone(), git.clone())));
        let expected: Vec<PathBuf> = if RECURSIVE_ROOT { vec![] } else { vec![git] };
        assert_eq!(filter.extra_dirs(), expected);
        // 不是仓库、也没有 .git：什么都不另外监听
        let filter = EventFilter::new(base.join("wt"), None);
        assert!(filter.extra_dirs().is_empty());
    }

    #[tokio::test]
    async fn bursts_flush_once_and_steady_writes_still_flush() {
        let flushed = Arc::new(AtomicUsize::new(0));
        let wake = Arc::new(Notify::new());
        let counter = flushed.clone();
        let task = tokio::spawn(debounce(
            wake.clone(),
            Duration::from_millis(100),
            Duration::from_millis(250),
            move || {
                counter.fetch_add(1, Ordering::SeqCst);
            },
        ));
        for _ in 0..20 {
            wake.notify_one();
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(flushed.load(Ordering::SeqCst), 1);

        // 每 10 ms 一个事件，安静期永远等不到：靠最长等待也要发
        let steady = tokio::time::Instant::now();
        while steady.elapsed() < Duration::from_millis(900) {
            wake.notify_one();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(flushed.load(Ordering::SeqCst) >= 3);
        task.abort();
    }

    async fn next_change(rx: &mut mpsc::Receiver<Envelope>, within: Duration) -> Option<Value> {
        let envelope = tokio::time::timeout(within, rx.recv()).await.ok()??;
        let Envelope::Notification(notification) = envelope else {
            return None;
        };
        assert_eq!(notification.method, NOTIF_CHANGED);
        Some(notification.params)
    }

    #[tokio::test]
    async fn subscribers_hear_about_changes_until_the_last_one_leaves() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write(&root.join("src/main.rs"), "fn main() {}");
        let watchers = Arc::new(Watchers::default());
        let (tx_a, mut rx_a) = mpsc::channel(16);
        let (tx_b, mut rx_b) = mpsc::channel(16);
        for (client, outbound) in [(1, tx_a), (2, tx_b)] {
            let subscriber = Subscriber {
                workspace: format!("{}/", root.display()),
                outbound,
            };
            watchers
                .subscribe(root.clone(), client, subscriber)
                .await
                .unwrap();
        }
        assert_eq!(watchers.watching_recursively(&root), RECURSIVE_ROOT);

        // 构建产物不算；根目录下的文件在 Linux 上也看得到
        write(&root.join("node_modules/x.js"), "x");
        assert!(next_change(&mut rx_a, Duration::from_millis(600))
            .await
            .is_none());
        write(&root.join("notes.md"), "hello");
        let params = next_change(&mut rx_a, Duration::from_secs(5)).await;
        assert_eq!(
            params,
            Some(json!({ "workspace": format!("{}/", root.display()) }))
        );
        assert!(next_change(&mut rx_b, Duration::from_secs(5))
            .await
            .is_some());

        // 只按原来的写法退订；最后一个走了才停
        watchers.release(1, |_, workspace| workspace == "/elsewhere");
        watchers.release(1, |_, workspace| workspace.ends_with('/'));
        assert!(lock(&watchers.map).contains_key(&root));
        write(&root.join("notes.md"), "again");
        assert!(next_change(&mut rx_b, Duration::from_secs(5))
            .await
            .is_some());
        assert!(next_change(&mut rx_a, Duration::from_millis(300))
            .await
            .is_none());

        // 改看别的工作区：原来那个没人看了就停
        let other = tempfile::tempdir().unwrap();
        let other_root = other.path().canonicalize().unwrap();
        let (tx_c, _rx_c) = mpsc::channel(16);
        let subscriber = Subscriber {
            workspace: other_root.display().to_string(),
            outbound: tx_c,
        };
        watchers
            .subscribe(other_root.clone(), 2, subscriber)
            .await
            .unwrap();
        assert!(!lock(&watchers.map).contains_key(&root));
        assert!(lock(&watchers.map).contains_key(&other_root));
        watchers.release(2, |_, _| true);
        assert!(lock(&watchers.map).is_empty());
        assert!(!watchers.watching_recursively(&other_root));
    }
}
