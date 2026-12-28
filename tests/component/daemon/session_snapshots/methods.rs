//! More than one snapshot method in one daemon: an ID always works with the
//! method that made it, and the setting only says where new ones go.
use super::*;
use awman::engine::error::EngineError;
use awman::engine::git::frontend::GitFrontend;
use awman::engine::git::remote_push::RemotePushGit;
use awman::engine::git::snapshot::{SnapshotMethod, SnapshotRemoval};
use awman::engine::git::transport::TransportGuard;

type Result<T> = std::result::Result<T, EngineError>;

const FAKE: &str = "fake.1";

/// Keeps each snapshot as a directory with all the objects that it needs, in
/// place of a store that has nothing to do with the repository.
struct FakeMethod(PathBuf);

fn copy_new(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_new(&entry.path(), &target);
        } else if !target.exists() {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

impl FakeMethod {
    fn place(&self, id: &SnapshotId) -> PathBuf {
        self.0.join(id.to_string())
    }
}

impl SnapshotMethod for FakeMethod {
    fn store(
        &self,
        source: &RemotePushGit,
        id: &SnapshotId,
        _: &mut dyn GitFrontend,
        _: &TransportGuard,
    ) -> Result<()> {
        copy_new(&source.metadata_dir().join("objects"), &self.place(id));
        Ok(())
    }

    fn is_stored(
        &self,
        id: &SnapshotId,
        _: &mut dyn GitFrontend,
        _: &TransportGuard,
    ) -> Result<bool> {
        Ok(self.place(id).is_dir())
    }

    fn fetch(
        &self,
        id: &SnapshotId,
        target: &RemotePushGit,
        _: &mut dyn GitFrontend,
        _: &TransportGuard,
    ) -> Result<()> {
        if !self.place(id).is_dir() {
            return Err(EngineError::SnapshotNotFound { id: id.to_string() });
        }
        copy_new(&self.place(id), &target.metadata_dir().join("objects"));
        Ok(())
    }

    fn list(
        &self,
        key: &SnapshotKey,
        _: &mut dyn GitFrontend,
        _: &TransportGuard,
    ) -> Result<Vec<SnapshotId>> {
        let ids = names(&self.0).into_iter().map(|id| id.parse().unwrap());
        Ok(ids.filter(|id: &SnapshotId| id.key() == key).collect())
    }

    fn remove_older(
        &self,
        key: &SnapshotKey,
        epoch: u64,
        keep: Option<&SnapshotId>,
        going: &mut dyn FnMut(&mut Vec<SnapshotId>) -> Result<()>,
        sink: &mut dyn GitFrontend,
        guard: &TransportGuard,
    ) -> Result<SnapshotRemoval> {
        if let Some(keep) = keep.filter(|keep| keep.method() == FAKE) {
            if !self.is_stored(keep, sink, guard)? {
                return Err(EngineError::SnapshotNotFound {
                    id: keep.to_string(),
                });
            }
        }
        let mut removed = self.list(key, sink, guard)?;
        removed.retain(|id| id.may_remove(epoch, keep));
        going(&mut removed)?;
        for id in &removed {
            std::fs::remove_dir_all(self.place(id)).unwrap();
        }
        Ok(SnapshotRemoval {
            removed,
            failed: Vec::new(),
        })
    }
}

/// The IDs that the fake method has, in no order that matters.
fn names(store: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(store).unwrap();
    let names = entries.map(|entry| entry.unwrap().file_name().into_string().unwrap());
    names.collect()
}

impl World {
    /// Restart the daemon with the fake method, which gets the new snapshots if
    /// the setting names it.
    async fn restart_with_fake(&mut self, for_new: bool) -> PathBuf {
        let store = self.host.s.root().join("fake-store");
        std::fs::create_dir_all(&store).unwrap();
        let place = store.clone();
        let make = move |_: &_| Arc::new(FakeMethod(place.clone())) as Arc<dyn SnapshotMethod>;
        let methods = SnapshotMethods::default().with(FAKE, make);
        self.methods = match for_new {
            true => methods.storing_with(FAKE),
            false => methods,
        };
        self.restart().await;
        store
    }

    async fn snapshot_status(&self) -> Value {
        self.ask("GET", "/v1/status", None).await.1["snapshots"].clone()
    }

    async fn release_older(&self, keep: Value) -> (u16, Value) {
        let body = json!({"repo_url": self.host.url, "key": "thread-42",
            "lease_epoch": 1, "keep": keep});
        self.ask("POST", RELEASE, Some(body)).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ids_of_every_method_work_whatever_the_setting_says() {
    let mut world = World::start(
        "daemon::session_snapshots::methods::ids_of_every_method_work_whatever_the_setting_says",
    )
    .await;
    let store = world.restart_with_fake(false).await;
    let both = json!(["git-refs", "fake"]);
    let status = world.snapshot_status().await;
    assert_eq!(status, json!({"method": "git-refs", "readable": both}));
    let session = world.ready(json!({"push": true})).await;
    session.write("new.txt", "1");
    let first = session.take(1, true).await;
    assert_eq!(world.stored(), std::slice::from_ref(&first));
    let (path, clone) = (session.path.clone(), session.clone.clone());
    drop(session);

    // The setting changes under a session that has a snapshot.
    world.restart_with_fake(true).await;
    let status = world.snapshot_status().await;
    assert_eq!(status, json!({"method": "fake", "readable": both}));
    let session = Session {
        world: &world,
        path: path.clone(),
        clone: clone.clone(),
    };
    assert_eq!(session.take(1, false).await, first);
    session.write("new.txt", "2");
    let second = session.take(1, true).await;
    assert!(second.starts_with("fake.1."), "{second}");
    assert_eq!(second.parse::<SnapshotId>().unwrap().number(), 2);
    assert_eq!(names(&store), std::slice::from_ref(&second));
    assert_eq!(world.stored(), std::slice::from_ref(&first));
    for (id, text) in [(&first, "1"), (&second, "2")] {
        assert_eq!(session.get(id, 0).await.1["state"], "stored");
        let next = world.from(id).await;
        assert_eq!(next.read("new.txt"), Some(text.into()));
        assert_eq!(next.head(), session.head());
        assert_eq!(next.take(1, false).await, *id);
    }

    // `stored` of one method removes what is older in the other.
    session.write("new.txt", "3");
    let body = json!({"lease_epoch": 1, "stored": second});
    let (third, _, state) = session.post_settled(body).await;
    assert_eq!(state["state"], "stored", "{state}");
    wait_for_async("older ones are gone", Duration::from_secs(10), || async {
        world.stored().is_empty().then_some(())
    })
    .await;
    assert_eq!(names(&store).len(), 2);

    // awman's own push is newer than a snapshot, whatever made that.
    session.write("new.txt", "pushed");
    session.command().await;
    let next = world.from(&third).await;
    assert_eq!(next.head(), world.branch());
    assert_eq!(next.read("new.txt"), Some("pushed".into()));
    drop((session, next));

    // The setting is back, and the IDs still work.
    world.restart_with_fake(false).await;
    let session = Session {
        world: &world,
        path,
        clone,
    };
    assert_eq!(session.get(&third, 0).await.1["state"], "stored");
    session.write("new.txt", "5");
    let fifth = session.take(1, true).await;
    assert!(fifth.starts_with("git-refs.1."), "{fifth}");
    let released = world.release_older(json!(third)).await;
    assert_eq!(released, (200, json!({"removed": 1, "failed": 0})));
    assert_eq!(names(&store), std::slice::from_ref(&third));
    // The other snapshot, and the note of the push.
    let released = world.release_older(json!(fifth)).await;
    assert_eq!(released, (200, json!({"removed": 2, "failed": 0})));
    assert_eq!(world.stored(), std::slice::from_ref(&fifth));
    // One that is gone, by the method that made it: nothing else goes.
    let (status, answer) = world.release_older(json!(third)).await;
    let code = &answer["code"];
    assert_eq!((status, code), (404, &json!("snapshot_not_found")));
    let body = json!({"snapshots": {"key": "thread-42", "from": third}});
    let failed = world.session(body).await;
    assert_eq!(failed["setup_error"]["code"], "snapshot_not_found");
    let released = world.release_older(Value::Null).await;
    assert_eq!(released, (200, json!({"removed": 1, "failed": 0})));
    assert_eq!(world.stored(), [""; 0]);
    drop(session);
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_id_of_a_method_that_is_not_here_is_refused_everywhere() {
    let mut world = World::start(
        "daemon::session_snapshots::methods::an_id_of_a_method_that_is_not_here_is_refused_everywhere",
    )
    .await;
    let store = world.restart_with_fake(true).await;
    let session = world.ready(json!({})).await;
    session.write("new.txt", "1");
    let id = session.take(1, true).await;
    let (path, clone) = (session.path.clone(), session.clone.clone());
    drop(session);

    world.methods = SnapshotMethods::default();
    world.restart().await;
    let session = Session {
        world: &world,
        path,
        clone,
    };
    let create = json!({"session_type": "remote", "branch": "work/42",
        "repo_url": world.host.url, "snapshots": {"key": "thread-42", "from": id}});
    for (status, answer) in [
        world.ask("POST", SESSIONS, Some(create)).await,
        session.post(json!({"lease_epoch": 1, "stored": id})).await,
        session.get(&id, 0).await,
        world.release_older(json!(id)).await,
    ] {
        let code = &answer["code"];
        assert_eq!((status, code), (409, &json!("snapshot_method_unavailable")));
        assert_eq!(answer["details"], json!({"method": FAKE}));
    }
    // The session goes on, and what it has is left alone.
    session.write("new.txt", "2");
    let next = session.take(1, true).await;
    assert_eq!(next.parse::<SnapshotId>().unwrap().number(), 2);
    assert_eq!(world.release("origin.git", 1).await["removed"], 1);
    assert_eq!(names(&store), [id]);
    drop(session);
    world.finish().await;
}
