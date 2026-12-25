//! Tests of `snapshot`, and of what it saved in `ls`, `prune` and `--from`. The fake runtime really
//! runs its scripts, so most need the tools a Unix host has.

use super::*;

fn table(text: &str) -> Table {
    text.parse().unwrap()
}

#[test]
fn a_server_properties_is_read_as_the_server_writes_it() {
    let p = properties("#Minecraft\nlevel-name=my world\nmotd=a\\: b\\=c\nempty=\n!x=y\nnothing\n");
    assert_eq!(p.len(), 3);
    assert_eq!(
        (&*p["level-name"], &*p["motd"], &*p["empty"]),
        ("my world", "a: b=c", "")
    );
}

#[test]
fn what_changed_is_named() {
    let said = |names: &[&str]| {
        let lines: Vec<String> = names
            .iter()
            .map(|n| format!("tar: ./{n}: file changed as we read it"))
            .collect();
        changed(&lines.join("\n"))
    };
    let start = "Changed while it was copied, so maybe not whole: ";
    assert_eq!(said(&["plugins/a/x.db"]), format!("{start}plugins/a/x.db"));
    assert_eq!(
        said(&["1", "2", "3", "4", "5", "6", "7"]),
        format!("{start}1, 2, 3, 4, 5 and 2 more")
    );
    assert_eq!(changed("tar: something else"), format!("{start}some files"));
    assert_eq!(
        said(&["a\x1b[31mb"]),
        format!("{start}a[31mb"),
        "nothing for the terminal"
    );
}

#[test]
fn the_recipe_is_the_boxs_with_its_files() {
    let mut snap = Snapshot::default();
    snap.guest.server.kind = "paper".into();
    snap.guest.server.version = "1.21.4".into();
    snap.guest.server.build = Some(232);
    let files = Files {
        jars: vec!["plugins"],
        others: vec!["ops.json".into()],
    };
    let base = "[server]\ntype = \"paper@1.21.4\"\neula = true\n[java]\nargs = [\"-Da=b\"]\n\
                [snapshot]\nsettle = \"5s\"\nwarmup = [\"lp creategroup a\"]\n";
    let t = recipe(table(base), "net", &snap, Some("world"), &files);
    let want = "name = \"net\"\nplugins = [\"server/plugins\"]\n\
                [server]\ntype = \"paper@1.21.4#232\"\neula = true\n[java]\nargs = [\"-Da=b\"]\n\
                [snapshot]\nsettle = \"5s\"\n[world]\npath = \"server/world\"\n\
                [[files]]\nsrc = \"server/ops.json\"\ndest = \"ops.json\"\n";
    assert_eq!(t, table(want));
    // A jar of one's own comes out of the box; one from the web is fetched again.
    let of = |server: &str| {
        let t = recipe(table(server), "net", &snap, None, &Files::default());
        t["server"].as_table().unwrap().clone()
    };
    let jar = of("[server]\ntype = \"paper\"\njar = \"mine.jar\"\n");
    assert_eq!(
        (&jar["type"], &jar["jar"]),
        (&"paper".into(), &"server/paper.jar".into())
    );
    let web = of("[server]\ntype = \"paper\"\nurl = \"https://x/y.jar\"\n");
    assert_eq!(
        (&web["type"], &web["url"]),
        (&"paper".into(), &"https://x/y.jar".into())
    );
}

#[test]
fn a_box_with_an_unknown_recipe_is_asked() {
    let mut snap = Snapshot::default();
    snap.guest.server.kind = "paper".into();
    snap.guest.server.version = "1.21.4".into();
    snap.guest.server.build = Some(232);
    snap.fingerprint.memory_mib = 3072;
    snap.fingerprint.vcpus = 2;
    let props = properties("server-port=25565\npvp=false\nview-distance=5\nmotd=hi\n");
    let want = "[server]\ntype = \"paper@1.21.4#232\"\neula = true\n\
                [server.properties]\npvp = false\nview-distance = 5\nmotd = \"hi\"\n\
                [vm]\nmemory_mib = 3072\nvcpus = 2\n";
    assert_eq!(unknown(&snap, &props), table(want));
    // Without a build it is a jar of one's own.
    snap.guest.server.build = None;
    let t = unknown(&snap, &props);
    assert_eq!(
        (&t["server"]["type"], &t["server"]["jar"]),
        (&"paper".into(), &"paper.jar".into())
    );
}

#[test]
fn what_is_beside_the_world() {
    let d = tempfile::tempdir().unwrap();
    let write = |p: &str| {
        let p = d.path().join(p);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "x").unwrap();
    };
    for f in [
        "world/level.dat",
        "worldly/level.dat",
        "plugins/A.jar",
        "plugins/B.jar",
        "plugins/A/lib/c.jar",
        "ops.json",
    ] {
        write(f);
    }
    let mut left = Vec::new();
    let f = beside(d.path(), "world", &mut left).unwrap();
    assert_eq!(f.jars, ["plugins"]);
    assert_eq!(f.others, ["ops.json", "plugins/A/lib/c.jar", "worldly/level.dat"]);
    assert!(left.is_empty());
    // Too many: the folder with the most goes as a whole, also from the disk.
    for i in 0..MAX_FILES {
        write(&format!("plugins/map/tiles/{i}"));
    }
    let f = beside(d.path(), "world", &mut left).unwrap();
    assert_eq!(f.others.len(), 3);
    assert_eq!(
        left,
        ["plugins/map (4000 files, and at most 4000 fit beside the world)"]
    );
    assert!(!d.path().join("plugins/map/tiles/0").exists());
    assert_eq!(size(d.path()).unwrap().files, 6);
}

#[test]
fn folders_are_counted_by_plugin() {
    for (file, of) in [
        ("ops.json", "ops.json"),
        ("config/a.yml", "config"),
        ("plugins/map/a", "plugins/map"),
        ("plugins/map/a/b/c", "plugins/map"),
    ] {
        assert_eq!(tree::slashed(&folder(Path::new(file))), of);
    }
}

#[cfg(unix)]
mod shell {
    use super::*;
    use crate::testkit::{Reply, TestEnv};
    use serde_json::Value;
    use std::os::unix::fs::PermissionsExt;

    const EXEC: &str = "POST /v1/instances/i-1/exec";

    fn write(p: impl AsRef<Path>, data: impl AsRef<[u8]>) {
        let p = p.as_ref();
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, data).unwrap();
    }

    /// A box `lab` (`i-1`) on a server that somebody has worked with.
    fn with_box() -> TestEnv {
        let t = TestEnv::new();
        t.engine.add_snapshot("snp_1", "box-paper-1");
        t.engine.add_instance("i-1", "lab", "snp_1");
        t.engine
            .on_exec("save-off", &["Automatic saving is now disabled"]);
        t.engine
            .on_exec("save-all flush", &["Saving the game", "Saved the game"]);
        let server = t.engine.server_dir("i-1");
        write(server.join("server.properties"), "level-name=world\npvp=false\n");
        for f in [
            "world/level.dat",
            "world/session.lock",
            "world_nether/DIM-1/region/r.0.0.mca",
            "plugins/spark/tmp/big",
            "plugins/.paper-remapped/Shop.jar",
            "plugins/Shop/data.yml",
            "ops.json",
            "eula.txt",
            "paper.jar",
            "logs/latest.log",
            "libraries/a.jar",
            "cache/mojang.jar",
            "lost+found/a",
            ".propel/launch.json",
        ] {
            write(server.join(f), f);
        }
        let jar = plugin(&t, "Shop.jar", "name: Shop\nversion: 1.0\nmain: a.B\n");
        std::fs::copy(jar, server.join("plugins/Shop.jar")).unwrap();
        t
    }

    /// A plugin's jar at `at`.
    fn plugin(t: &TestEnv, at: &str, yml: &str) -> PathBuf {
        let at = t.path(at);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        crate::plugins::tests::jar(&at, &[("plugin.yml", yml), ("a/B.class", "")]);
        at
    }

    fn store(t: &TestEnv) -> Store {
        Store::of(&t.ctx()).unwrap()
    }

    /// The plugin jars that a build was sent with, in order.
    fn jars(build: &Value) -> Vec<String> {
        let entries = build["inputs"]["plugins"].as_object().unwrap().values();
        let jars = entries.flat_map(|e| e.as_array().unwrap());
        jars.map(|j| j["name"].as_str().unwrap().to_owned()).collect()
    }

    /// The console lines that the box got.
    fn lines(t: &TestEnv) -> Vec<String> {
        let seen = t.engine.seen_of(EXEC);
        let lines = seen.iter().filter_map(|s| s.body["line"].as_str());
        lines.map(str::to_owned).collect()
    }

    fn files(dir: &Path) -> Vec<String> {
        let all = tree::files(dir, &|m| Error::internal(m)).unwrap();
        all.iter().map(|p| tree::slashed(p)).collect()
    }

    #[test]
    fn saves_what_the_box_has_become() {
        let t = with_box();
        store(&t).keep_recipe(
            "box-paper-1",
            "[server]\ntype = \"paper@1.21.4\"\neula = true\n[java]\nargs = [\"-Da=b\"]\n",
        );
        let (code, out, err) = t.run(&["snapshot", "lab", "--name", "net"]);
        assert_eq!((code, out.as_str()), (0, ""), "{err}");
        assert!(err.contains("Saved lab as net (5 files, "), "{err}");
        assert!(err.contains("as the plugins last wrote it"), "{err}");
        assert!(err.contains("propel box start --from net"), "{err}");
        assert!(!err.contains('⚠'), "{err}");
        let dir = store(&t).dir("net");
        let want = [
            "propel.toml",
            "saved.json",
            "server/ops.json",
            "server/plugins/Shop/data.yml",
            "server/plugins/Shop.jar",
            "server/world/level.dat",
            "server/world_nether/DIM-1/region/r.0.0.mca",
        ];
        assert_eq!(files(&dir), want);
        let t2 = table(&std::fs::read_to_string(dir.join("propel.toml")).unwrap());
        assert_eq!(t2["java"]["args"][0].as_str(), Some("-Da=b"));
        assert_eq!(t2["server"]["type"].as_str(), Some("paper@1.21.4#100"));
        // The worlds lay still only while they were packed, and before they were fetched.
        assert_eq!(lines(&t), ["save-off", "save-all flush", "save-on"]);
        let seen = t.engine.seen_of(EXEC);
        let at = |what: &str| {
            seen.iter()
                .position(|s| s.body.to_string().contains(what))
                .unwrap()
        };
        assert!(at("tar -c") < at("save-on") && at("save-on") < at("tail -c"));
        // Nothing is left in the box, nor here.
        assert_eq!(std::fs::read_dir(t.engine.guest_tmp("i-1")).unwrap().count(), 0);
        assert_eq!(store(&t).tidy(), 0);
        assert_eq!(t.engine.instances().len(), 1, "the box goes on running");
        // It may hold secrets.
        let mode = |p: PathBuf| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(dir.parent().unwrap().into()), 0o700);
        assert_eq!(mode(dir.join("server/plugins")), 0o700);
        assert_eq!(mode(dir.join("server/plugins/Shop/data.yml")), 0o600);
        assert_eq!(mode(dir.join("propel.toml")), 0o600);
    }

    #[test]
    fn says_what_is_not_in_it() {
        let t = with_box();
        let server = t.engine.server_dir("i-1");
        write(server.join("plugins/Log/db.sqlite"), "SQLite format 3\0and more");
        write(server.join("plugins/Log/short"), "SQL");
        std::os::unix::fs::symlink("/etc/passwd", server.join("plugins/link")).unwrap();
        write(server.join("plugins/a\\b"), "x");
        store(&t).keep_recipe(
            "box-paper-1",
            "[server]\ntype = \"paper@1.21.4\"\neula = true\n[snapshot]\nwarmup = [\"x\"]\n",
        );
        let (code, out, err) = t.run(&["snapshot", "lab", "--json"]);
        assert_eq!((code, err.as_str()), (0, ""));
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            (&v["name"], &v["box"]),
            (&json!("lab"), &json!("lab")),
            "its own name"
        );
        assert_eq!((&v["stopped"], &v["files"]), (&json!(false), &json!(7)));
        let said: Vec<&str> = v["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|w| w.as_str())
            .collect();
        assert_eq!(said.len(), 4, "{said:?}");
        assert!(
            said[0].contains("had it open: plugins/Log/db.sqlite. That"),
            "{said:?}"
        );
        assert!(said[1].contains("plugins/link\" (a symlink)"), "{said:?}");
        assert!(said[2].contains("b\" (a recipe can't name it)"), "{said:?}");
        assert!(said[3].contains("warmup commands"), "{said:?}");
        // From a machine that didn't start the box.
        let t = with_box();
        let (code, _, err) = t.run(&["snapshot", "lab"]);
        assert_eq!(code, 0, "{err}");
        assert!(
            err.contains("The recipe that lab was started with isn't here"),
            "{err}"
        );
        let recipe = std::fs::read_to_string(store(&t).recipe("lab")).unwrap();
        assert!(
            recipe.contains("pvp = false") && recipe.contains("memory_mib = 2048"),
            "{recipe}"
        );
    }

    #[test]
    fn saving_goes_on_as_it_was_before() {
        // Off already: that was somebody's wish.
        let t = with_box();
        t.engine.on_exec("save-off", &["Saving is already turned off"]);
        assert_eq!(t.run(&["snapshot", "lab"]).0, 0);
        assert_eq!(lines(&t), ["save-off", "save-all flush"]);
        // Off already, as a killed one of these left it.
        let t = with_box();
        t.engine.on_exec("save-off", &["Saving is already turned off"]);
        let mark = t.engine.guest_tmp("i-1").join("propel-box-save-off");
        write(&mark, "");
        assert_eq!(t.run(&["snapshot", "lab"]).0, 0);
        assert_eq!(lines(&t).last().unwrap(), "save-on");
        assert!(!mark.exists());
        // After an error, too, and nothing half is left.
        let t = with_box();
        t.engine.on_exec("save-all flush", &["Unknown command"]);
        let (code, _, err) = t.run(&["snapshot", "lab"]);
        assert_eq!(code, 11, "{err}");
        assert!(
            err.contains("didn't save its worlds") && err.contains("--stop"),
            "{err}"
        );
        assert_eq!(lines(&t).last().unwrap(), "save-on");
        assert!(store(&t).list().is_empty());
        assert_eq!(store(&t).tidy(), 0);
    }

    #[test]
    fn a_stop_signal_leaves_the_box_as_it_was() {
        let t = with_box();
        t.engine.set_shell_delay(Duration::from_millis(300));
        let ctx = t.ctx();
        let signal = ctx.signal;
        let stop = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1100));
            signal.store(2, std::sync::atomic::Ordering::SeqCst);
        });
        let (code, _, _) = t.run_with(&ctx, &["snapshot", "lab"]);
        stop.join().unwrap();
        assert_eq!(code, 130);
        assert_eq!(lines(&t).last().unwrap(), "save-on");
        assert!(store(&t).list().is_empty());
        assert_eq!(store(&t).tidy(), 0);
    }

    /// A JDK whose `jcmd` does as if the server had stopped at once.
    fn with_jdk(t: &TestEnv, said: &str) {
        let tool = |name: &str, text: &str| {
            let p = t.path("bin").join(name);
            write(&p, format!("#!/bin/sh\n{text}\n"));
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        tool("javac", "[ -s Hold.java ]");
        tool("jar", "[ -s manifest ]");
        tool(
            "jcmd",
            &format!("for d; do :; done; : > \"$d/stopped\"; echo '{said}'"),
        );
        t.engine.set_guest_path(&t.path("bin"));
    }

    #[test]
    fn stop_ends_the_server_in_the_ordinary_way_first() {
        let t = with_box();
        with_jdk(&t, "return code: 0");
        write(
            t.engine.server_dir("i-1").join("plugins/a.db"),
            "SQLite format 3\0",
        );
        let (code, _, err) = t.run(&["snapshot", "lab", "--name", "net", "--stop"]);
        assert_eq!(code, 0, "{err}");
        assert!(err.contains("), and stopped it"), "{err}");
        assert!(
            !err.contains("last wrote it") && !err.contains("Copied while"),
            "{err}"
        );
        assert_eq!(lines(&t), ["stop"]);
        assert!(t.engine.instances().is_empty(), "the box is gone");
        assert!(store(&t).find("net").is_some());
        // Where that can't be done, the server isn't stopped.
        let t = with_box();
        with_jdk(&t, "return code: 102");
        let (code, _, err) = t.run(&["snapshot", "lab", "--stop"]);
        assert_eq!(code, 14, "{err}");
        assert!(err.contains("return code: 102"), "{err}");
        assert!(lines(&t).is_empty() && !err.contains("has stopped"), "{err}");
    }

    #[test]
    fn what_fails_after_a_stop_can_be_tried_again() {
        let t = with_box();
        with_jdk(&t, "return code: 0");
        let tar = t.path("bin/tar");
        write(
            &tar,
            "#!/bin/sh\necho 'tar: No space left on device' >&2; exit 2\n",
        );
        std::fs::set_permissions(&tar, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (code, _, err) = t.run(&["snapshot", "lab", "--stop"]);
        assert_eq!(code, 14, "{err}");
        assert!(err.contains("has stopped, and nothing is saved"), "{err}");
        assert!(err.contains("run the same command again"), "{err}");
        assert_eq!(t.engine.instances().len(), 1);
        std::fs::remove_file(tar).unwrap();
        let (code, _, err) = t.run(&["snapshot", "lab", "--stop"]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(lines(&t), ["stop"], "once");
    }

    #[test]
    fn one_of_the_same_name_is_asked_for() {
        let t = with_box();
        assert_eq!(t.run(&["snapshot", "lab"]).0, 0);
        write(t.engine.server_dir("i-1").join("new.yml"), "x");
        let has_new = || store(&t).dir("lab").join("server/new.yml").exists();
        // Nobody to ask.
        let (code, _, err) = t.run(&["snapshot", "lab"]);
        assert_eq!(code, 14, "{err}");
        assert!(
            err.contains("lab is there already") && err.contains("--yes"),
            "{err}"
        );
        let mut ctx = t.ctx();
        ctx.stdin_tty = true;
        ctx.answer = || Some("y\n".into());
        assert_eq!(t.run_with(&ctx, &["snapshot", "lab", "--json"]).0, 14);
        ctx.answer = || Some("\n".into());
        let (code, _, err) = t.run_with(&ctx, &["snapshot", "lab"]);
        assert_eq!(code, 130, "{err}");
        assert!(err.contains("Replace it? (y/N): "), "{err}");
        assert!(!has_new() && lines(&t).len() == 3, "the box wasn't touched");
        ctx.answer = || Some("Yes\n".into());
        assert_eq!(t.run_with(&ctx, &["snapshot", "lab"]).0, 0);
        assert!(has_new());
        assert_eq!(t.run(&["snapshot", "lab", "-y"]).0, 0);
    }

    #[test]
    fn what_can_not_be_saved_is_refused() {
        let t = with_box();
        for name in ["box-x", "A", "con", "nul.x", "com1", "a.", "snp_1"] {
            let (code, _, err) = t.run(&["snapshot", "lab", "--name", name]);
            assert_eq!(code, 14, "{name}: {err}");
            assert!(err.contains("can't be called"), "{err}");
        }
        t.engine
            .edit_snapshot("snp_1", &json!({"guest": {"server": {"type": "velocity"}}}));
        let (code, _, err) = t.run(&["snapshot", "lab"]);
        assert_eq!(code, 14);
        assert!(err.contains("Velocity proxy"), "{err}");
        assert_eq!(t.run(&["snapshot", "nope"]).0, 14);
        t.engine
            .edit_snapshot("snp_1", &json!({"guest": {"server": {"type": ""}}}));
        assert_eq!(t.run(&["snapshot", "lab"]).0, 14);
        // A box without a name of its own.
        t.engine.add_instance("i-2", "box-12345678", "snp_1");
        let (_, _, err) = t.run(&["snapshot", "box-12345678"]);
        assert!(err.contains("Choose a --name"), "{err}");
        assert!(t.engine.seen_of(EXEC).is_empty(), "nothing was done to it");
        let t = with_box();
        t.engine.edit_instance("i-1", &json!({"debug_exec": false}));
        assert_eq!(t.run(&["snapshot", "lab"]).0, 13);
    }

    #[test]
    fn a_new_server_starts_from_it() {
        let t = with_box();
        assert_eq!(t.run(&["snapshot", "lab", "--name", "net"]).0, 0);
        let (code, out, err) = t.run(&["start", "--from", "net", "--json"]);
        assert_eq!(code, 0, "{err}");
        assert!(
            err.contains("From") && err.contains("net (saved ") && err.contains(" ago from lab"),
            "{err}"
        );
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            (&v["from"]["name"], &v["from"]["box"]),
            (&json!("net"), &json!("lab"))
        );
        let builds = || t.engine.seen_of("POST /v1/snapshots");
        let sent = builds().pop().unwrap().body;
        assert!(sent["name"].as_str().unwrap().starts_with("box-net-"), "{sent}");
        assert_eq!(jars(&sent)[0], "Shop.jar", "{sent}");
        // Another jar of a plugin that it has takes that one's place; what is new is added.
        let new = plugin(&t, "Shop-2.jar", "name: Shop\nversion: 2.0\nmain: a.B\n");
        let more = plugin(&t, "More.jar", "name: More\nversion: 1\nmain: a.B\n");
        let (new, more) = (new.display().to_string(), more.display().to_string());
        let (code, _, err) = t.run(&["start", "--from", "net", "--plugin", &new, "--plugin", &more]);
        assert_eq!(code, 0, "{err}");
        let left = "server/plugins/Shop.jar in net is left out: --plugin has another Shop";
        assert!(err.contains(left), "{err}");
        let sent = builds().pop().unwrap().body;
        assert_eq!(jars(&sent), ["Shop-2.jar", "More.jar"], "{sent}");
        // The box from it knows its recipe again.
        assert_eq!(
            t.run(&["start", "--from", "net", "--name", "two", "--mem", "3G"])
                .0,
            0
        );
        let i = t
            .engine
            .instances()
            .into_iter()
            .find(|i| i["name"] == "two")
            .unwrap();
        let kept = store(&t)
            .kept_recipe(i["snapshot_name"].as_str().unwrap())
            .unwrap();
        assert_eq!(kept["vm"]["memory_mib"].as_integer(), Some(3072));
        assert!(
            !kept.contains_key("files") && !kept.contains_key("snapshot"),
            "{kept}"
        );
        // What isn't there, and what can't be meant.
        let (code, _, err) = t.run(&["start", "--from", "nte"]);
        assert_eq!(code, 14);
        assert!(
            err.contains("No saved server is called") && err.contains("There is net"),
            "{err}"
        );
        assert_eq!(t.run(&["start", "--from", "net", "--recipe", "x"]).0, 14);
    }

    #[test]
    fn a_projects_new_jar_replaces_the_saved_one() {
        let t = with_box();
        assert_eq!(t.run(&["snapshot", "lab", "--name", "net"]).0, 0);
        plugin(
            &t,
            "work/build/libs/Shop-2.jar",
            "name: Shop\nversion: 2.0\nmain: a.B\n",
        );
        write(t.path("work/build.gradle.kts"), "");
        write(t.path("work/propel.toml"), "[server]\ntype = \"paper@1.20.1\"\n");
        let (code, _, err) = t.run(&["start", "--from", "net", "--project"]);
        assert_eq!(code, 0, "{err}");
        let left = "server/plugins/Shop.jar in net is left out: this project's own build";
        assert!(err.contains(left), "{err}");
        let sent = t.engine.seen_of("POST /v1/snapshots").pop().unwrap().body;
        assert_eq!(jars(&sent)[0], "Shop-2.jar", "{sent}");
        assert!(
            sent["recipe"].as_str().unwrap().contains("paper@1.21.4#100"),
            "{sent}"
        );
        // In a project, too, only with --project.
        let (_, _, err) = t.run(&["start", "--from", "net"]);
        assert!(!err.contains("left out"), "{err}");
    }

    #[test]
    fn ls_shows_them_and_only_their_name_removes_them() {
        let t = with_box();
        assert_eq!(t.run(&["snapshot", "lab", "--name", "net"]).0, 0);
        let (_, out, _) = t.run(&["ls"]);
        let line = out
            .lines()
            .find(|l| l.starts_with("net "))
            .unwrap_or_else(|| panic!("{out}"));
        assert!(
            line.contains("paper@1.21.4#100") && line.ends_with("lab"),
            "{out}"
        );
        let (_, out, _) = t.run(&["ls", "--json"]);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            (&v["saved"][0]["name"], &v["saved"][0]["files"]),
            (&json!("net"), &json!(5))
        );
        // Never with the cached ones.
        t.engine.add_snapshot("snp_2", "box-old-1");
        for args in [
            &["prune"][..],
            &["prune", "--all"],
            &["prune", "--keep", "0", "-y"],
        ] {
            assert_eq!(t.run(args).0, 0);
            assert!(store(&t).find("net").is_some(), "{args:?}");
        }
        assert!(
            t.run(&["prune", "--all"])
                .2
                .contains("'propel box prune net' removes it")
        );
        // By name, and asked.
        let (code, _, err) = t.run(&["prune", "net"]);
        assert_eq!(code, 14, "{err}");
        assert!(
            err.contains("It can't be made again") && err.contains("--yes"),
            "{err}"
        );
        // All names are checked first.
        assert_eq!(t.run(&["prune", "net", "nope", "-y"]).0, 14);
        assert!(store(&t).find("net").is_some());
        t.engine.add_snapshot("snp_2", "box-old-1");
        let (code, out, err) = t.run(&["prune", "net", "net", "box-old-1", "-y", "--json"]);
        assert_eq!(code, 0, "{err}");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["removed"].as_array().unwrap().len(), 2, "{v}");
        assert_eq!(
            (&v["removed"][0]["name"], &v["removed"][0]["saved"]),
            (&json!("net"), &json!(true))
        );
        assert!(store(&t).list().is_empty());
        // Nobody else has to run for it.
        assert_eq!(t.run(&["snapshot", "lab"]).0, 0);
        t.engine_cli_fails();
        let (code, _, err) = t.run(&["prune", "lab", "-y"]);
        assert_eq!(code, 0, "{err}");
        assert!(err.contains("Removed lab ("), "{err}");
    }

    #[test]
    fn a_file_that_changed_is_a_warning() {
        let t = with_box();
        let tar = t.path("bin/tar");
        write(
            &tar,
            "#!/bin/sh\n/usr/bin/tar \"$@\" || /bin/tar \"$@\"\necho 'tar: ./ops.json: file changed as we read it' >&2\nexit 1\n",
        );
        std::fs::set_permissions(&tar, std::fs::Permissions::from_mode(0o755)).unwrap();
        t.engine.set_guest_path(&t.path("bin"));
        let (code, _, err) = t.run(&["snapshot", "lab"]);
        assert_eq!(code, 0, "{err}");
        assert!(err.contains("maybe not whole: ops.json"), "{err}");
        // An answer that isn't the script's.
        write(&tar, "#!/bin/sh\nexit 0\n");
        assert_ne!(t.run(&["snapshot", "lab", "-y"]).0, 0);
        assert!(store(&t).find("lab").is_some(), "the old one stays");
        let wrong = json!({"status": 0, "stdout": "x", "stderr": ""});
        t.engine.script(EXEC, Reply::json(200, &wrong));
        assert_eq!(t.run(&["snapshot", "lab", "-y"]).0, 1);
    }
}
