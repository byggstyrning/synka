//! ACC rollup polls: after a full walk, a poll asks the top folders' `lastModifiedTimeRollup`
//! (one request) and lists only the populated folders where something changed. The fake server
//! bumps the rollups as measured live on 2026-12-04 (docs/specs/aps-endpoints.md): a change
//! bumps every folder above it, both parents of a move, and a deleted folder turns hidden.
use super::tests::{fixture, row, Fixture};
use super::*;
use crate::test_support::{Fault, Server};

/// One folder or file of the fake project. Ids are the URN suffixes Synka keeps.
#[derive(Clone)]
struct Node {
    id: String,
    folder: bool,
    name: String,
    parent: Option<String>,
    /// `lastModifiedTime`, epoch ms.
    modified: i64,
    /// Folders: `lastModifiedTimeRollup`, epoch ms.
    rollup: i64,
    version: i64,
    hidden: bool,
}

struct World {
    /// The server clock, epoch ms (whole seconds, like ACC's stamps).
    clock: i64,
    nodes: Vec<Node>,
}

type Shared = Arc<Mutex<World>>;

impl World {
    fn new() -> World {
        let mut w = World {
            clock: 1_796_000_000_000,
            nodes: Vec::new(),
        };
        w.nodes.push(Node {
            id: "co.ROOT".into(),
            folder: true,
            name: "Project Files".into(),
            parent: None,
            modified: w.clock,
            rollup: w.clock,
            version: 0,
            hidden: false,
        });
        w
    }

    fn tick(&mut self) -> i64 {
        // Two minutes a step: more than the poll's margin, so an old change is not listed again.
        self.clock += 120_000;
        self.clock
    }

    fn get(&mut self, id: &str) -> &mut Node {
        self.nodes.iter_mut().find(|n| n.id == id).unwrap()
    }

    /// Stamp `folder` and every folder above it with `at`.
    fn bump(&mut self, folder: &str, at: i64) {
        let mut next = Some(folder.to_string());
        while let Some(id) = next {
            let n = self.get(&id);
            n.rollup = n.rollup.max(at);
            next = n.parent.clone();
        }
    }

    fn add(&mut self, id: &str, folder: bool, name: &str, parent: &str) {
        let at = self.tick();
        self.nodes.push(Node {
            id: id.into(),
            folder,
            name: name.into(),
            parent: Some(parent.into()),
            modified: at,
            rollup: at,
            version: 1,
            hidden: false,
        });
        self.bump(parent, at);
    }

    fn parent(&mut self, id: &str) -> String {
        self.get(id).parent.clone().unwrap()
    }

    fn revise(&mut self, id: &str) {
        let at = self.tick();
        let n = self.get(id);
        n.version += 1;
        n.modified = at;
        let parent = self.parent(id);
        self.bump(&parent, at);
    }

    fn move_to(&mut self, id: &str, to: &str) {
        let at = self.tick();
        let from = self.parent(id);
        let n = self.get(id);
        n.parent = Some(to.into());
        n.modified = at;
        self.bump(&from, at);
        self.bump(to, at);
    }

    fn delete(&mut self, id: &str) {
        let at = self.tick();
        let n = self.get(id);
        n.hidden = true;
        n.modified = at;
        if n.folder {
            // ACC renames a deleted folder to a GUID.
            n.name = "a4bb3353-e094-4024-9eb2-e8f65b12be86".into();
        }
        let parent = self.parent(id);
        self.bump(&parent, at);
    }

    /// Like `add`, but stamped `back_ms` before the server clock, and the folders above it take
    /// that older stamp: a change that landed late, while the last walk read the top folders.
    fn add_late(&mut self, id: &str, name: &str, parent: &str, back_ms: i64) {
        let at = self.clock - back_ms;
        self.nodes.push(Node {
            id: id.into(),
            folder: false,
            name: name.into(),
            parent: Some(parent.into()),
            modified: at,
            rollup: at,
            version: 1,
            hidden: false,
        });
        let mut next = Some(parent.to_string());
        while let Some(id) = next {
            let n = self.get(&id);
            n.rollup = at;
            next = n.parent.clone();
        }
    }
}

fn rfc(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap()
        .format("%Y-%m-%dT%H:%M:%S.0000000Z")
        .to_string()
}

fn folder_urn(id: &str) -> String {
    format!("urn:adsk.wipemea:fs.folder:{id}")
}

/// A folder or file as `contents` and `topFolders` show it, with a file's tip version.
fn json(n: &Node) -> (Value, Option<Value>) {
    let parent = n
        .parent
        .as_deref()
        .map(|p| json!({"data": {"type": "folders", "id": folder_urn(p)}}))
        .unwrap_or(json!({"data": null}));
    if n.folder {
        let row = json!({
            "type": "folders",
            "id": folder_urn(&n.id),
            "attributes": {
                "name": n.name,
                "lastModifiedTime": rfc(n.modified),
                "lastModifiedTimeRollup": rfc(n.rollup),
                "hidden": n.hidden
            },
            "relationships": {"parent": parent}
        });
        return (row, None);
    }
    let tip = format!("urn:adsk.wipemea:fs.file:vf.{}?version={}", n.id, n.version);
    let row = json!({
        "type": "items",
        "id": format!("urn:adsk.wipemea:dm.lineage:{}", n.id),
        "attributes": {"displayName": n.name, "lastModifiedTime": rfc(n.modified), "hidden": n.hidden},
        "relationships": {"parent": parent, "tip": {"data": {"type": "versions", "id": tip}}}
    });
    let version = json!({
        "type": "versions",
        "id": tip,
        "attributes": {
            "name": n.name,
            "versionNumber": n.version,
            "storageSize": 10 + n.version,
            "lastModifiedTime": rfc(n.modified)
        },
        "relationships": {"storage": {"data": {"type": "objects",
            "id": format!("urn:adsk.objects:os.object:wip.dm.emea.2/{}-{}", n.id, n.version)}}}
    });
    (row, Some(version))
}

/// A fake ACC project over `world`: `topFolders` shows "co.ROOT" (or nothing, when `no_top`),
/// and `contents` lists a folder's children, hidden ones included as ACC sends them.
async fn acc(world: Shared, no_top: Arc<std::sync::atomic::AtomicBool>) -> Server {
    Server::new(move |r, _| {
        let w = world.lock().unwrap();
        let body = if r.target.contains("/topFolders") {
            let data: Vec<Value> = if no_top.load(std::sync::atomic::Ordering::Relaxed) {
                Vec::new()
            } else {
                w.nodes
                    .iter()
                    .filter(|n| n.id == "co.ROOT")
                    .map(|n| json(n).0)
                    .collect()
            };
            json!({"data": data})
        } else if let Some(rest) = r.target.split_once("fs.folder%3A").map(|(_, rest)| rest) {
            let folder = rest.split('/').next().unwrap_or_default();
            if !r.target.contains("/contents") {
                return Fault::reply(404, "{}");
            }
            let (data, included): (Vec<Value>, Vec<Option<Value>>) = w
                .nodes
                .iter()
                .filter(|n| n.parent.as_deref() == Some(folder))
                .map(json)
                .unzip();
            json!({"data": data, "included": included.into_iter().flatten().collect::<Vec<_>>()})
        } else {
            return Fault::reply(404, "{}");
        };
        Fault::reply(200, body.to_string()).header("Content-Type", "application/vnd.api+json")
    })
    .await
}

struct Acc {
    f: Fixture,
    pid: Pid,
    server: Server,
    world: Shared,
    no_top: Arc<std::sync::atomic::AtomicBool>,
    engine: Arc<Engine>,
}

/// The populated folders: "Project Files" (co.ROOT) holds A and B; A holds A1, which holds
/// A1x; B holds B1. "co.N" in the root was never opened.
const OPENED: [(&str, &str); 5] = [
    ("co.A", "co.ROOT"),
    ("co.A1", "co.A"),
    ("co.A1x", "co.A1"),
    ("co.B", "co.ROOT"),
    ("co.B1", "co.B"),
];

/// A walked ACC project: files "L1" in A1x, "L2" in B1 and "L3" in A.
async fn setup(tag: &str) -> Acc {
    let world: Shared = Arc::new(Mutex::new(World::new()));
    {
        let mut w = world.lock().unwrap();
        for (id, parent) in OPENED {
            w.add(id, true, id.trim_start_matches("co."), parent);
        }
        w.add("co.N", true, "N", "co.ROOT");
        w.add("L1", false, "djup.pdf", "co.A1x");
        w.add("L2", false, "b.pdf", "co.B1");
        w.add("L3", false, "a.pdf", "co.A");
        // The last change before the walk is in the unopened folder: a poll that something
        // later starts lists the chain of the cursor's own change once more (the margin), and
        // N is not populated, so the tests below see exactly the folders of their change.
        w.add("L0", false, "n.pdf", "co.N");
        w.tick();
    }
    let no_top = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let server = acc(world.clone(), no_top.clone()).await;
    let mut f = fixture(tag);
    Arc::get_mut(&mut f.ctx).unwrap().api =
        crate::http::Api::for_test(&server.origin, Duration::from_secs(2));
    let pid = f.p.pid;
    f.ctx.store.set_populated(pid, "co.ROOT", true).unwrap();
    for (id, parent) in OPENED {
        let name = id.trim_start_matches("co.");
        f.ctx
            .store
            .upsert_item(&row(&f.p, id, Some(parent), name, Kind::Folder))
            .unwrap();
        f.ctx.store.set_populated(pid, id, true).unwrap();
    }
    let engine = Engine::new(f.ctx.clone());
    engine.st().tops_at.insert(pid, Instant::now());
    let acc = Acc {
        f,
        pid,
        server,
        world,
        no_top,
        engine,
    };
    let (_, kind, _) = acc.poll().await;
    assert_eq!(kind, "full", "the first poll walks every folder");
    acc
}

impl Acc {
    /// One poll as `poll_project` makes it, applied to the DB: the delta, the kind of poll
    /// from the requests it made, and the folders it listed.
    async fn poll(&self) -> (Delta, &'static str, Vec<String>) {
        let p = self.f.ctx.store.project(self.pid).unwrap().unwrap();
        let before = self.server.count();
        let (delta, _) = self.engine.walk_delta(&p).await.unwrap();
        self.f.ctx.store.apply_delta(self.pid, &delta).unwrap();
        let asked = &self.server.requests()[before..];
        let mut listed: Vec<String> = asked
            .iter()
            .filter(|r| r.target.contains("/contents"))
            .filter_map(|r| r.target.split_once("fs.folder%3A"))
            .map(|(_, rest)| rest.split('/').next().unwrap_or_default().to_string())
            .collect();
        listed.sort();
        let tops = asked
            .iter()
            .filter(|r| r.target.contains("/topFolders"))
            .count();
        let kind = if listed.len() == OPENED.len() + 1 {
            "full"
        } else if tops == 1 {
            "rollup"
        } else {
            "active"
        };
        (delta, kind, listed)
    }

    fn item(&self, id: &str) -> Option<Item> {
        self.f.ctx.store.item(self.pid, id).unwrap()
    }

    fn cursor(&self) -> Option<String> {
        self.f.ctx.store.project(self.pid).unwrap().unwrap().cursor
    }

    fn root_rollup(&self) -> i64 {
        self.world.lock().unwrap().get("co.ROOT").rollup
    }
}

fn sorted(ids: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = ids.iter().map(|s| s.to_string()).collect();
    out.sort();
    out
}

fn ids(items: &[Item]) -> Vec<&str> {
    let mut out: Vec<&str> = items.iter().map(|it| it.id.as_str()).collect();
    out.sort();
    out
}

#[tokio::test]
async fn a_quiet_project_costs_one_request() {
    let acc = setup("rollup-quiet").await;
    assert_eq!(
        acc.cursor(),
        Some(format!("acc:co.ROOT={}", acc.root_rollup())),
        "the full walk left the top folder's rollup as its cursor"
    );
    assert!(acc.item("L1").is_some() && acc.item("L2").is_some() && acc.item("L3").is_some());

    for _ in 0..3 {
        let before = acc.server.count();
        let (delta, kind, listed) = acc.poll().await;
        assert_eq!(kind, "rollup");
        assert!(listed.is_empty(), "{listed:?}");
        assert_eq!(acc.server.count() - before, 1, "only topFolders");
        assert!(delta.is_empty(), "{:?}", ids(&delta.upserts));
    }
}

#[tokio::test]
async fn a_deep_change_lists_only_the_folders_above_it() {
    let acc = setup("rollup-deep").await;
    {
        let mut w = acc.world.lock().unwrap();
        w.add("L4", false, "ny.pdf", "co.A1x");
        w.revise("L1");
    }
    let (delta, kind, listed) = acc.poll().await;
    assert_eq!(kind, "rollup");
    assert_eq!(listed, sorted(&["co.ROOT", "co.A", "co.A1", "co.A1x"]));
    assert_eq!(ids(&delta.upserts), vec!["L1", "L4"]);
    assert_eq!(acc.item("L1").unwrap().remote_version, Some(2));
    assert_eq!(
        acc.cursor(),
        Some(format!("acc:co.ROOT={}", acc.root_rollup())),
        "the cursor moves on"
    );

    let (delta, _, listed) = acc.poll().await;
    assert!(listed.is_empty() && delta.is_empty(), "{listed:?}");
}

#[tokio::test]
async fn a_move_lists_both_parents_and_a_delete_removes_the_item() {
    let acc = setup("rollup-move").await;
    {
        let mut w = acc.world.lock().unwrap();
        w.move_to("L1", "co.B1");
        w.delete("L3");
    }
    let (delta, _, listed) = acc.poll().await;
    assert_eq!(
        listed,
        sorted(&["co.ROOT", "co.A", "co.A1", "co.A1x", "co.B", "co.B1"])
    );
    // The move shows as gone from A1x and new in B1: the apply keeps the item, in B1.
    assert!(delta.deletes.contains(&"L3".to_string()));
    assert!(delta.upserts.iter().any(|u| u.id == "L1"));
    assert_eq!(acc.item("L1").unwrap().parent.as_deref(), Some("co.B1"));
    assert!(acc.item("L3").is_none());
}

#[tokio::test]
async fn a_deleted_folder_takes_its_subtree_and_is_not_listed() {
    let acc = setup("rollup-folder").await;
    acc.world.lock().unwrap().delete("co.A1");
    let (_, _, listed) = acc.poll().await;
    // A1 turned hidden in A's listing: the delta removes it, and nothing below it is asked for.
    assert_eq!(listed, sorted(&["co.ROOT", "co.A"]));
    assert!(acc.item("co.A1").is_none());
    assert!(acc.item("co.A1x").is_none() && acc.item("L1").is_none());
    assert!(acc.item("co.B1").is_some() && acc.item("L2").is_some());
}

#[tokio::test]
async fn a_change_in_an_unopened_folder_moves_the_cursor_without_listing_it() {
    let acc = setup("rollup-unopened").await;
    acc.world
        .lock()
        .unwrap()
        .add("L5", false, "dold.pdf", "co.N");
    let (delta, kind, listed) = acc.poll().await;
    assert_eq!(kind, "rollup");
    assert_eq!(listed, sorted(&["co.ROOT"]), "N is not populated");
    assert!(delta.upserts.is_empty() && delta.deletes.is_empty());
    assert_eq!(
        acc.cursor(),
        Some(format!("acc:co.ROOT={}", acc.root_rollup()))
    );

    let before = acc.server.count();
    let (_, _, listed) = acc.poll().await;
    assert!(listed.is_empty());
    assert_eq!(acc.server.count() - before, 1);
}

#[tokio::test]
async fn a_change_stamped_inside_the_margin_is_still_found() {
    let acc = setup("rollup-margin").await;
    // Stamped 30 s before the cursor: it landed while the walk read the top folders. The top
    // folder's rollup differs from the cursor's, and B's chain is inside the margin.
    let cursor = acc.root_rollup();
    let back = acc.world.lock().unwrap().clock - cursor + 30_000;
    acc.world
        .lock()
        .unwrap()
        .add_late("L6", "sen.pdf", "co.B1", back);
    let (delta, _, listed) = acc.poll().await;
    assert_eq!(listed, sorted(&["co.ROOT", "co.B", "co.B1"]));
    assert_eq!(ids(&delta.upserts), vec!["L6"]);
}

#[tokio::test]
async fn sync_now_lists_every_folder_and_time_alone_does_not() {
    let acc = setup("rollup-full").await;
    acc.engine.st().hot.want_full(acc.pid);
    let (_, kind, _) = acc.poll().await;
    assert_eq!(kind, "full");
    let (_, kind, _) = acc.poll().await;
    assert_eq!(kind, "rollup");

    // A day after the last full walk it is still a rollup poll.
    let day_ago = long_ago();
    acc.engine.st().hot.walked_all(acc.pid, day_ago);
    let (_, kind, _) = acc.poll().await;
    assert_eq!(kind, "rollup");
}

#[tokio::test]
async fn a_missing_top_folder_turns_the_poll_into_a_full_walk() {
    let acc = setup("rollup-top-gone").await;
    let cursor = acc.cursor();
    acc.no_top.store(true, std::sync::atomic::Ordering::Relaxed);
    acc.world.lock().unwrap().add("L7", false, "c.pdf", "co.B1");
    let (delta, kind, _) = acc.poll().await;
    assert_eq!(kind, "full", "every folder is listed");
    assert_eq!(ids(&delta.upserts), vec!["L7"]);
    assert_eq!(
        acc.cursor(),
        cursor,
        "without the top folder's rollup the cursor stays"
    );
}

#[test]
fn a_rollup_cursor_is_read_only_from_its_own_kind() {
    let tops = HashMap::from([
        ("co.B".to_string(), 1_796_000_120_000),
        ("co.A".to_string(), 1_796_000_000_000),
    ]);
    let text = rollup_cursor_text(&tops);
    assert_eq!(text, "acc:co.A=1796000000000,co.B=1796000120000");
    assert_eq!(rollup_cursor(&text), Some(tops));
    assert_eq!(rollup_cursor("sb:1796000000000000000"), None);
    assert_eq!(rollup_cursor(r#"{"f":"a","d":"b"}"#), None);
    assert_eq!(rollup_cursor("acc:co.A"), None);
    assert_eq!(rollup_cursor("acc:co.A=x"), None);
    assert_eq!(rollup_cursor("acc:=1"), None);
    assert_eq!(since_cursor(&text), None);
}

#[tokio::test]
async fn a_restart_polls_from_the_cursor_instead_of_walking_again() {
    let acc = setup("rollup-restart").await;
    // A new engine on the same DB: the in-memory tiers are gone, the DB remembers the walk.
    let engine = Engine::new(acc.f.ctx.clone());
    engine.st().tops_at.insert(acc.pid, Instant::now());
    let acc = Acc { engine, ..acc };
    let (_, kind, listed) = acc.poll().await;
    assert_eq!(kind, "rollup", "{listed:?}");
    assert!(listed.is_empty());
}

#[tokio::test]
async fn a_restart_without_a_remembered_walk_walks_again() {
    let acc = setup("rollup-restart-unknown").await;
    // A DB from before the walk was remembered.
    acc.f
        .ctx
        .store
        .kv_set(&hot::full_walk_key(acc.pid), None)
        .unwrap();
    let engine = Engine::new(acc.f.ctx.clone());
    engine.st().tops_at.insert(acc.pid, Instant::now());
    let acc = Acc { engine, ..acc };
    let (_, kind, _) = acc.poll().await;
    assert_eq!(kind, "full");
    let (_, kind, _) = acc.poll().await;
    assert_eq!(kind, "rollup", "the walk was remembered again");
}

#[tokio::test]
async fn sync_now_after_a_restart_still_walks_in_full() {
    let acc = setup("rollup-restart-sync-now").await;
    let engine = Engine::new(acc.f.ctx.clone());
    engine.st().tops_at.insert(acc.pid, Instant::now());
    engine.st().hot.want_full(acc.pid);
    let acc = Acc { engine, ..acc };
    let (_, kind, _) = acc.poll().await;
    assert_eq!(kind, "full", "the DB's walk does not override Sync now");
}

/// The latest of a day, two hours or an hour ago that this machine's clock can express (an
/// `Instant` cannot go back past boot): a walk that long ago, for "time alone never walks".
fn long_ago() -> Instant {
    let now = Instant::now();
    [24 * 60 * 60, 2 * 60 * 60, 61 * 60]
        .into_iter()
        .find_map(|s| now.checked_sub(Duration::from_secs(s)))
        .unwrap_or(now)
}
