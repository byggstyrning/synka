//! StreamBIM `since` polls: after a full walk, a poll asks only what changed (two requests), and
//! the answer is applied as a folder listing would be. The fake server follows what was measured
//! live on 2026-12-04 (docs/specs/streambim-endpoints.md §5.6), including that a folder delete
//! does not report the documents and subfolders inside it.
use super::provider_tests::streambim_session;
use super::tests::{fixture, row, Fixture};
use super::*;
use crate::streambim_auth::StreamBimAccounts;
use crate::test_support::{Fault, Server};

/// One folder or document of the fake project.
#[derive(Clone)]
struct Res {
    id: String,
    folder: bool,
    name: String,
    parent: String,
    revision: i64,
    /// `last-modified`, epoch ns.
    modified: i64,
    deleted: bool,
}

#[derive(Default)]
struct World {
    /// The server clock, epoch ns.
    clock: i64,
    rows: Vec<Res>,
}

impl World {
    fn tick(&mut self) -> i64 {
        // Two minutes a step: more than the poll's margin, so an old change is not read again.
        self.clock += 120_000_000_000;
        self.clock
    }

    fn get(&mut self, id: &str) -> &mut Res {
        self.rows.iter_mut().find(|r| r.id == id).unwrap()
    }

    fn add(&mut self, id: &str, folder: bool, name: &str, parent: &str) {
        let modified = self.tick();
        self.rows.push(Res {
            id: id.into(),
            folder,
            name: name.into(),
            parent: parent.into(),
            revision: 1,
            modified,
            deleted: false,
        });
    }

    fn rename(&mut self, id: &str, name: &str) {
        let at = self.tick();
        let r = self.get(id);
        r.name = name.into();
        r.modified = at;
    }

    fn revise(&mut self, id: &str) {
        let at = self.tick();
        let r = self.get(id);
        r.revision += 1;
        r.modified = at;
    }

    fn move_to(&mut self, id: &str, parent: &str) {
        let at = self.tick();
        let r = self.get(id);
        r.parent = parent.into();
        r.modified = at;
    }

    fn delete_document(&mut self, id: &str) {
        let at = self.tick();
        let r = self.get(id);
        r.deleted = true;
        r.modified = at;
    }

    /// As measured: the folder is deleted and bumped; the documents below it are deleted
    /// without a bump; the subfolders stay as they are.
    fn delete_folder(&mut self, id: &str) {
        let at = self.tick();
        let r = self.get(id);
        r.deleted = true;
        r.modified = at;
        let below = self.below(id);
        for r in self.rows.iter_mut() {
            if !r.folder && below.contains(&r.parent) {
                r.deleted = true;
            }
        }
    }

    /// `id` and every folder below it.
    fn below(&self, id: &str) -> HashSet<String> {
        let mut out = HashSet::from([id.to_string()]);
        loop {
            let more: Vec<String> = self
                .rows
                .iter()
                .filter(|r| r.folder && out.contains(&r.parent) && !out.contains(&r.id))
                .map(|r| r.id.clone())
                .collect();
            if more.is_empty() {
                return out;
            }
            out.extend(more);
        }
    }

    fn json(r: &Res) -> Value {
        let attrs = if r.folder {
            json!({"name": r.name, "is-deleted": r.deleted, "last-modified": "2026-12-04T20:00:00Z"})
        } else {
            json!({"filename": r.name, "revision": r.revision, "is-deleted": r.deleted,
                   "last-modified": "2026-12-04T20:00:00Z"})
        };
        json!({
            "id": r.id,
            "type": if r.folder { "folders" } else { "documents" },
            "attributes": attrs,
            "relationships": {"parent": {"data": {"id": r.parent, "type": "folders"}}}
        })
    }
}

type Shared = Arc<Mutex<World>>;

/// The value of the query parameter `key` (percent-encoded, with its '=') in `target`.
fn param(target: &str, key: &str) -> Option<String> {
    let rest = target.split_once(key)?.1;
    Some(rest.split('&').next().unwrap_or_default().to_string())
}

async fn streambim(world: Shared) -> Server {
    Server::new(move |r, _| {
        let w = world.lock().unwrap();
        let t = &r.target;
        let folders = t.contains("/folders?");
        if !folders && !t.contains("/documents?") {
            return Fault::reply(404, "{}");
        }
        let since = param(t, "filter%5Bsince%5D=").map(|s| s.parse::<i64>().unwrap());
        let deleted = param(t, "filter%5BisDeleted%5D=").map(|s| s == "true");
        let parent = param(t, "filter%5Bparent%5D=");
        let data: Vec<Value> = w
            .rows
            .iter()
            .filter(|r| r.folder == folders && r.id != "0")
            .filter(|r| since.is_none_or(|s| r.modified >= s))
            .filter(|r| deleted.is_none_or(|d| r.deleted == d))
            .filter(|r| parent.as_ref().is_none_or(|p| &r.parent == p))
            .map(World::json)
            .collect();
        let total = data.len();
        let body = if folders {
            json!({ "data": data })
        } else {
            json!({"data": data, "meta": {"total": total, "timestamp": w.clock.to_string()}})
        };
        Fault::reply(200, body.to_string()).header("Content-Type", "application/vnd.api+json")
    })
    .await
}

struct Sb {
    f: Fixture,
    pid: Pid,
    server: Server,
    world: Shared,
    engine: Arc<Engine>,
}

/// A signed-in StreamBIM project: the top folder "0" holds folders "1", "2" and "3" (populated
/// here), "3" holds "31" (populated), and "9" is a folder nobody opened. "d10" is in "1" and
/// "d310" in "31".
async fn setup(tag: &str) -> Sb {
    let world = Shared::default();
    {
        let mut w = world.lock().unwrap();
        for (id, parent) in [("1", "0"), ("2", "0"), ("3", "0"), ("31", "3"), ("9", "0")] {
            w.add(id, true, &format!("Mapp {id}"), parent);
        }
        w.add("10", false, "ritning.pdf", "1");
        w.add("310", false, "beskrivning.pdf", "31");
        // The walk's cursor comes later than every change above, beyond the poll's margin.
        w.tick();
    }
    let server = streambim(world.clone()).await;
    let mut f = fixture(tag);
    let state = f.ctx.paths.state_dir.clone();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    Arc::get_mut(&mut f.ctx).unwrap().streambim = Arc::new(StreamBimAccounts::load(http, &state));
    streambim_session(&f, "app", &server.origin);

    let mut p = f.p.clone();
    p.pid = 0;
    p.provider = Provider::StreamBim;
    p.hub_id = "streambim:app".into();
    p.hub_name = "StreamBIM".into();
    p.project_id = "streambim:app:1552".into();
    p.name = "Bygge".into();
    p.root_folder_urn = "0".into();
    p.urn_ns = String::new();
    p.oss_scopes = None;
    p.cursor = None;
    p.tops = vec![TopFolder {
        id: "0".into(),
        name: "Dokument".into(),
    }];
    p.meta = Some(
        json!({"region": "app", "base": server.origin, "project": "1552", "account": "app"})
            .to_string(),
    );
    let pid = f.ctx.store.upsert_project(&p).unwrap();
    p.pid = pid;
    // The project directory is StreamBIM's root folder "0".
    let root = row(&p, "0", None, "Bygge", Kind::ProjectRoot);
    f.ctx.store.upsert_item(&root).unwrap();
    f.ctx.store.set_populated(pid, "0", true).unwrap();
    let opened = [
        ("1", "0", "Mapp 1"),
        ("2", "0", "Mapp 2"),
        ("3", "0", "Mapp 3"),
        ("31", "3", "Mapp 31"),
    ];
    p.pid = pid;
    for (id, parent, name) in opened {
        let folder = row(&p, id, Some(parent), name, Kind::Folder);
        f.ctx.store.upsert_item(&folder).unwrap();
        f.ctx.store.set_populated(pid, id, true).unwrap();
    }
    // "9" was listed in "0" but never opened.
    f.ctx
        .store
        .upsert_item(&row(&p, "9", Some("0"), "Mapp 9", Kind::Folder))
        .unwrap();
    f.ctx.store.set_populated(pid, "9", false).unwrap();

    let engine = Engine::new(f.ctx.clone());
    engine.st().tops_at.insert(pid, Instant::now());
    let sb = Sb {
        f,
        pid,
        server,
        world,
        engine,
    };
    // The first poll walks every folder and leaves the cursor.
    let (_, kind) = sb.poll().await;
    assert_eq!(kind, "full");
    sb
}

impl Sb {
    /// One poll as `poll_project` makes it, applied to the DB: the delta, and the kind of poll
    /// ("full", "active" or "since") from the requests it made.
    async fn poll(&self) -> (Delta, &'static str) {
        let p = self.f.ctx.store.project(self.pid).unwrap().unwrap();
        let before = self.server.count();
        let (delta, _) = self.engine.walk_delta(&p).await.unwrap();
        self.f.ctx.store.apply_delta(self.pid, &delta).unwrap();
        let asked = &self.server.requests()[before..];
        let kind = if asked
            .iter()
            .any(|r| r.target.contains("filter%5Bsince%5D="))
        {
            assert_eq!(asked.len(), 2, "a since poll is two requests");
            "since"
        } else if asked
            .iter()
            .filter(|r| r.target.contains("filter%5Bparent%5D="))
            .count()
            == 5
        {
            "full"
        } else {
            "active"
        };
        (delta, kind)
    }

    fn item(&self, id: &str) -> Option<Item> {
        self.f.ctx.store.item(self.pid, id).unwrap()
    }

    fn cursor(&self) -> Option<String> {
        self.f.ctx.store.project(self.pid).unwrap().unwrap().cursor
    }
}

fn ids(items: &[Item]) -> Vec<&str> {
    let mut out: Vec<&str> = items.iter().map(|it| it.id.as_str()).collect();
    out.sort();
    out
}

#[tokio::test]
async fn after_a_full_walk_a_poll_asks_only_what_changed() {
    let sb = setup("since-basic").await;
    let clock = sb.world.lock().unwrap().clock;
    assert_eq!(
        sb.cursor(),
        Some(format!("sb:{clock}")),
        "the walk left its cursor"
    );
    assert!(sb.item("d10").is_some() && sb.item("d310").is_some());

    let (delta, kind) = sb.poll().await;
    assert_eq!(kind, "since");
    assert!(
        delta.is_empty(),
        "nothing changed: {:?}",
        ids(&delta.upserts)
    );
    let asked = sb.server.requests();
    let since = param(&asked[asked.len() - 2].target, "filter%5Bsince%5D=").unwrap();
    assert_eq!(
        since.parse::<i64>().unwrap(),
        clock - SINCE_MARGIN_NS,
        "a minute before the cursor"
    );

    {
        let mut w = sb.world.lock().unwrap();
        w.add("20", false, "nytt.pdf", "2");
        w.rename("10", "ritning-B.pdf");
        w.revise("310");
    }
    let (delta, kind) = sb.poll().await;
    assert_eq!(kind, "since");
    assert_eq!(ids(&delta.upserts), ["d10", "d20", "d310"]);
    assert_eq!(sb.item("d10").unwrap().name, "ritning-B.pdf");
    assert_eq!(sb.item("d20").unwrap().parent.as_deref(), Some("2"));
    assert_eq!(sb.item("d310").unwrap().remote_version, Some(2));
    let clock = sb.world.lock().unwrap().clock;
    assert_eq!(
        sb.cursor(),
        Some(format!("sb:{clock}")),
        "the cursor moved on"
    );

    let (delta, _) = sb.poll().await;
    assert!(delta.is_empty(), "read once: {:?}", ids(&delta.upserts));
}

#[tokio::test]
async fn a_move_out_of_view_and_a_delete_remove_the_item() {
    let sb = setup("since-gone").await;
    {
        let mut w = sb.world.lock().unwrap();
        w.add("90", false, "annan.pdf", "9");
        w.move_to("10", "9");
        w.delete_document("310");
    }
    let (delta, kind) = sb.poll().await;
    assert_eq!(kind, "since");
    assert!(
        delta.upserts.is_empty(),
        "nothing new in an unopened folder"
    );
    let mut deletes = delta.deletes.clone();
    deletes.sort();
    assert_eq!(deletes, ["d10", "d310"]);
    assert!(sb.item("d10").is_none() && sb.item("d310").is_none());

    // Back into an opened folder: the drawing returns.
    sb.world.lock().unwrap().move_to("10", "2");
    let (delta, _) = sb.poll().await;
    assert_eq!(ids(&delta.upserts), ["d10"]);
    assert_eq!(sb.item("d10").unwrap().parent.as_deref(), Some("2"));
}

#[tokio::test]
async fn a_deleted_folder_takes_what_is_inside_it_although_the_server_reports_only_the_folder() {
    let sb = setup("since-folder").await;
    sb.world.lock().unwrap().delete_folder("3");
    let (delta, kind) = sb.poll().await;
    assert_eq!(kind, "since");
    assert_eq!(delta.deletes, ["3"], "the server reports the folder alone");
    for id in ["3", "31", "d310"] {
        assert!(sb.item(id).is_none(), "{id} is gone with its folder");
    }
    assert!(sb.item("d10").is_some(), "the rest stays");
}

#[tokio::test]
async fn new_and_renamed_folders_count_only_in_opened_folders() {
    let sb = setup("since-folders").await;
    {
        let mut w = sb.world.lock().unwrap();
        w.add("4", true, "Mapp 4", "0");
        w.add("91", true, "Mapp 91", "9");
        w.rename("2", "Mapp två");
    }
    let (delta, kind) = sb.poll().await;
    assert_eq!(kind, "since");
    assert_eq!(ids(&delta.upserts), ["2", "4"]);
    let new = sb.item("4").unwrap();
    assert!(!new.populated, "a new folder waits until it is opened");
    let renamed = sb.item("2").unwrap();
    assert_eq!(renamed.name, "Mapp två");
    assert!(renamed.populated, "a rename keeps the folder opened");
    assert!(sb.item("91").is_none());
}

#[tokio::test]
async fn sync_now_and_the_hourly_safety_net_walk_every_folder() {
    let sb = setup("since-full").await;
    assert_eq!(sb.poll().await.1, "since");

    sb.engine.st().hot.want_full(sb.pid);
    sb.world.lock().unwrap().add("21", false, "ny.pdf", "2");
    let (delta, kind) = sb.poll().await;
    assert_eq!(kind, "full", "Sync now lists every folder");
    assert_eq!(ids(&delta.upserts), ["d21"]);
    let clock = sb.world.lock().unwrap().clock;
    assert_eq!(sb.cursor(), Some(format!("sb:{clock}")));
    assert_eq!(sb.poll().await.1, "since");

    // Time alone never walks in full again: a day later it is still a `since` poll.
    let day_ago = long_ago();
    sb.engine.st().hot.walked_all(sb.pid, day_ago);
    assert_eq!(sb.poll().await.1, "since");
}

#[test]
fn a_since_cursor_is_read_only_from_its_own_kind() {
    assert_eq!(
        since_cursor("sb:1796416640477681931"),
        Some(1_796_416_640_477_681_931)
    );
    assert_eq!(since_cursor(&since_cursor_text("42")), Some(42));
    assert_eq!(since_cursor("eyJmZWVkIjoxfQ"), None, "an ACC feed cursor");
    assert_eq!(since_cursor("sb:"), None);
    assert_eq!(since_cursor("sb:0"), None);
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
