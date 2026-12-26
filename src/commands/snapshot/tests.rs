//! Tests of `snapshot`, and of what it saved in `ls`, `prune` and `--from`. The fake runtime really
//! runs its scripts, so most need the tools a Unix host has.

use super::*;

fn table(text: &str) -> Table {
    text.parse().unwrap()
}

#[test]
fn a_server_properties_is_read_as_the_server_writes_it() {
    let p = properties("#Minecraft\nlevel-name=my world\nmotd=a\\: b\\=c\nempty=\n!x=y\nnothing\n");
    assert_eq!(p.len(), 4);
    assert_eq!(
        (&*p["level-name"], &*p["motd"], &*p["empty"], &*p["nothing"]),
        ("my world", "a: b=c", "", "")
    );
    // All that Java reads, for one that a person or a plugin wrote.
    for (text, key, value) in [
        ("a : b ", "a", "b "),
        ("  a\tb=c", "a", "b=c"),
        ("a\\ b=c", "a b", "c"),
        ("a=b\\\n   c\r\nx=y", "a", "bc"),
        ("a=b\\\\\nc=d", "a", "b\\"),
        ("a=\\u00a7c\\ud83d\\ude00\\n\\t\\q\\u12", "a", "§c😀\n\tq12"),
        ("a=x\\", "a", "x"),
    ] {
        let p = properties(text);
        assert_eq!(p.get(key).map(String::as_str), Some(value), "{text:?}: {p:?}");
    }
}

#[test]
fn the_settings_of_the_box_go_into_the_recipe() {
    let read = "level-name=my world\nserver-port=25565\nwhite-list=true\nview-distance=5\n\
                motd=\\u00a7c a\\: b\\nc\\\\d\nresource-pack=https\\://x/y?a\\=b\nlead=\\  x\n";
    let props = properties(read);
    let mut said = Vec::new();
    let t = settings(&props, None, &mut said);
    let want = "level-name = \"my world\"\nwhite-list = true\nview-distance = 5\n\
                motd = '\\u00a7c a: b\\nc\\\\d'\nresource-pack = \"https://x/y?a=b\"\nlead = '\\  x'\n";
    assert_eq!(t, table(want));
    assert!(said.is_empty(), "{said:?}");
    // The runtime writes them as they are, and the server reads the same.
    let written: String = t
        .iter()
        .map(|(k, v)| match v {
            toml::Value::String(s) => format!("{k}={s}\n"),
            v => format!("{k}={v}\n"),
        })
        .collect();
    let mut again = properties(&written);
    again.insert("server-port".into(), "25565".into());
    assert_eq!(again, props);
    // ASCII only, as older versions read it as Latin-1.
    assert_eq!(escaped("H\u{e9} \u{1f600}"), "H\\u00e9 \\ud83d\\ude00");
    // But the runtime needs the world's own name.
    let named = settings(&properties("level-name=W\\u00e9lt\n"), None, &mut said);
    assert_eq!(named["level-name"].as_str(), Some("W\u{e9}lt"));
    assert!(said.pop().unwrap().contains("starts with a new world"));
    // What it can't have is named.
    let props = properties("server-port=25570\nlevel-name=../x\na\\ b=c\n");
    assert_eq!(level(&props), "world");
    assert!(settings(&props, None, &mut said).is_empty());
    assert_eq!(said.len(), 3, "{said:?}");
    assert!(
        said.iter()
            .any(|s| s.contains("server-port=25570 of server.properties"))
    );
}

#[test]
fn a_server_is_pinned_to_what_the_box_runs() {
    let mut snap = Snapshot::default();
    let mut of = |kind: &str, build: Option<u64>, server: &str, loaders: &str| {
        snap.guest.server.kind = kind.into();
        snap.guest.server.version = "1.21.4".into();
        snap.guest.server.build = build;
        let mut t = table(server);
        let known = pin(&mut t, &snap, loaders);
        (t["type"].as_str().unwrap().to_owned(), known, t)
    };
    let pinned = |(kind, known, _): (String, bool, Table)| (kind, known);
    let to = |kind: &str, known| (kind.to_owned(), known);
    assert_eq!(
        pinned(of("paper", Some(232), "type = \"paper@1.21.4\"", "")),
        to("paper@1.21.4#232", true)
    );
    // Fabric has no build, and the runtime doesn't say its loader: the box has it.
    let fabric = "type = \"fabric@1.21.4\"";
    assert_eq!(
        pinned(of("fabric", None, fabric, "0.16.9")),
        to("fabric@1.21.4+0.16.9", true)
    );
    assert_eq!(pinned(of("fabric", None, fabric, "")), to("fabric@1.21.4", false));
    let kept = "type = \"fabric@1.21.4+0.16.9\"";
    assert_eq!(
        pinned(of("fabric", None, kept, "0.16.9\n0.17.0")),
        to("fabric@1.21.4+0.16.9", true)
    );
    // A jar of one's own comes out of the box; one from the web is fetched again.
    let (kind, _, jar) = of(
        "paper",
        None,
        "type = \"paper\"\njar = \"/x/mine.jar\"\nsha256 = \"a\"",
        "",
    );
    assert!(!jar.contains_key("sha256"));
    assert_eq!((&*kind, jar["jar"].as_str()), ("paper", Some("server/paper.jar")));
    let (kind, _, web) = of("paper", None, "type = \"paper\"\nurl = \"https://x/y.jar\"", "");
    assert_eq!((&*kind, web["url"].as_str()), ("paper", Some("https://x/y.jar")));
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
    let files = Files {
        own: Vec::new(),
        jars: vec!["plugins"],
        others: vec!["ops.json".into()],
    };
    let base = "[server]\ntype = \"paper@1.21.4#232\"\neula = true\n[java]\nargs = [\"-Da=b\"]\n\
                [snapshot]\nsettle = \"5s\"\nwarmup = [\"lp creategroup a\"]\n";
    let t = recipe(table(base), "net", Some("world"), &files);
    let want = "name = \"net\"\nplugins = [\"server/plugins\"]\n\
                [server]\ntype = \"paper@1.21.4#232\"\neula = true\n[java]\nargs = [\"-Da=b\"]\n\
                [snapshot]\nsettle = \"5s\"\n[world]\npath = \"server/world\"\n\
                [[files]]\nsrc = \"server/ops.json\"\ndest = \"ops.json\"\n";
    assert_eq!(t, table(want));
}

#[test]
fn a_box_with_an_unknown_recipe_is_asked() {
    let mut snap = Snapshot::default();
    snap.guest.server.kind = "paper".into();
    snap.guest.server.version = "1.21.4".into();
    snap.guest.server.build = Some(232);
    snap.fingerprint.memory_mib = 3072;
    snap.fingerprint.vcpus = 2;
    let want = "[server]\ntype = \"paper@1.21.4#232\"\neula = true\n\
                [vm]\nmemory_mib = 3072\nvcpus = 2\n";
    assert_eq!(unknown(&snap), table(want));
    // Without a build it is a jar of one's own.
    snap.guest.server.build = None;
    let t = unknown(&snap);
    assert_eq!(
        (&t["server"]["type"], &t["server"]["jar"]),
        (&"paper".into(), &"paper.jar".into())
    );
}

#[test]
fn what_is_beside_the_world() {
    let d = tempfile::tempdir().unwrap();
    let write = |p: &str| {
        let p = d.path().join(SERVER).join(p);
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
    // What macOS makes is named, unless it is the world's.
    for f in ["plugins/._A.jar", "plugins/A/.DS_Store", "world/.DS_Store"] {
        write(f);
    }
    let f = beside(d.path(), "world", &mut left).unwrap();
    assert_eq!((f.jars.len(), f.others.len()), (1, 3));
    assert_eq!(
        left,
        ["what macOS makes by itself: plugins/._A.jar, plugins/A/.DS_Store"]
    );
    left.clear();
    // Too many: the folder with the most goes as a whole, but isn't lost.
    for i in 0..MAX_FILES {
        write(&format!("plugins/map/tiles/{i}"));
    }
    let f = beside(d.path(), "world", &mut left).unwrap();
    assert_eq!(f.others.len(), 3);
    assert_eq!(
        left,
        ["plugins/map (4000 files, and at most 4000 fit beside the world)"]
    );
    assert!(!d.path().join("server/plugins/map/tiles/0").exists());
    assert!(d.path().join("left-out/plugins/map/tiles/0").exists());
    assert_eq!(size(&d.path().join(SERVER)).unwrap().files, 7);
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
        assert_eq!((&v["stopped"], &v["files"]), (&json!(false), &json!(8)));
        let said: Vec<&str> = v["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|w| w.as_str())
            .collect();
        assert_eq!(said.len(), 5, "{said:?}");
        assert!(
            said[0].contains("had it open: plugins/Log/db.sqlite. That"),
            "{said:?}"
        );
        assert!(said[1].contains("plugins/link\" (a symlink)"), "{said:?}");
        assert!(said[2].contains("b\" (a recipe can't name it)"), "{said:?}");
        assert!(
            said[3].contains("box-saved/lab/left-out, for yourself"),
            "{said:?}"
        );
        assert!(said[4].contains("warmup commands"), "{said:?}");
        assert!(store(&t).dir("lab").join("left-out/plugins/a\\b").exists());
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
        // Whatever goes wrong then, it isn't taken for a killed one's.
        t.engine.on_exec("save-all flush", &["Unknown command"]);
        assert_eq!(t.run(&["snapshot", "lab", "-y"]).0, 11);
        t.engine.on_exec("save-all flush", &["Saved the game"]);
        assert_eq!(t.run(&["snapshot", "lab", "-y"]).0, 0);
        assert!(!lines(&t).contains(&"save-on".to_owned()), "{:?}", lines(&t));
        // Another line that says "already".
        let t = with_box();
        t.engine.on_exec(
            "save-off",
            &["Automatic saving is now disabled", "[Shop] Bob is already here"],
        );
        assert_eq!(t.run(&["snapshot", "lab"]).0, 0);
        assert_eq!(lines(&t).last().unwrap(), "save-on");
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
        assert!(store(&t).list().unwrap().is_empty());
        assert_eq!(store(&t).tidy(), 0);
    }

    /// The last thing that the box was told of saving.
    fn switch(t: &TestEnv) -> String {
        let got = lines(t);
        let last = got.iter().rfind(|l| *l == "save-off" || *l == "save-on");
        last.unwrap_or_else(|| panic!("{got:?}")).clone()
    }

    #[test]
    fn a_stop_signal_leaves_the_box_as_it_was() {
        use crate::signals::{SIGINT, SIGTERM};
        // The box gets it only when whoever doesn't wait for the answer is long gone.
        let late = Duration::from_millis(400);
        let mark = "propel-box-save-off";
        for at in [mark, r#""save-off""#, r#""save-all flush""#, "$d/archive"] {
            for (sig, exit) in [(SIGINT, 130), (SIGTERM, 143)] {
                let t = with_box();
                let ctx = t.ctx();
                t.engine.stop_at(at, ctx.signal, sig, late);
                let (code, _, err) = t.run_with(&ctx, &["snapshot", "lab"]);
                // All that the box was sent has reached it.
                std::thread::sleep(late * 2);
                // One more `save-all flush` after it does no harm.
                assert_eq!(switch(&t), "save-on", "{at}: {err}");
                assert!(!err.contains("Automatic saving"), "{err}");
                assert!(!err.contains(AGAIN_ENDS_IT), "it was quick: {err}");
                assert!(!t.engine.guest_tmp("i-1").join(mark).exists());
                assert_eq!(code, exit, "{at}: {err}");
                assert!(store(&t).list().unwrap().is_empty());
                assert_eq!(store(&t).tidy(), 0);
            }
        }
    }

    /// How often the box was asked what its server does.
    fn looks(t: &TestEnv) -> usize {
        let seen = t.engine.seen_of(EXEC);
        seen.iter()
            .filter(|s| s.body.to_string().contains("$1/stopped"))
            .count()
    }

    const AGAIN_ENDS_IT: &str = "waiting for the runtime; Ctrl-C again to stop waiting";

    #[test]
    fn who_does_not_wait_for_the_answer_is_told_that_saving_may_be_off() {
        use crate::signals::{AGAIN, SIGINT, SIGTERM};
        const LATE: Duration = Duration::from_secs(2);
        // Ctrl-C twice, `kill` twice, and a runtime that says nothing more, also after Ctrl-C once: all long
        // before the answer.
        for (signal, code) in [
            (SIGINT | AGAIN, 130),
            (SIGTERM | AGAIN, 143),
            (0, 13),
            (SIGINT, 130),
        ] {
            let t = with_box();
            let mut ctx = t.ctx();
            let twice = signal & AGAIN != 0;
            ctx.calm_wait.silent = if twice { LATE * 9 } else { ctx.calm_wait.hurried };
            t.engine.stop_at(r#""save-off""#, ctx.signal, signal, LATE);
            let begun = Instant::now();
            let (exit, _, err) = t.run_with(&ctx, &["snapshot", "lab", "--json"]);
            assert!(begun.elapsed() < LATE, "{:?}", begun.elapsed());
            assert_eq!(exit, code, "{err}");
            let v: Value = serde_json::from_str(&err).unwrap();
            let e = &v["error"];
            assert_eq!(e["details"]["saving"], "off", "{v}");
            let hint = e["hint"].as_str().unwrap();
            assert!(
                hint.contains("Automatic saving of lab may still be off")
                    && hint.contains("'propel box exec lab save-on' turns it on"),
                "{hint}"
            );
            // It was right to say so, and the next one turns it on.
            assert_eq!(lines(&t), ["save-on"]);
            std::thread::sleep(LATE.saturating_sub(begun.elapsed()) + Duration::from_millis(300));
            assert_eq!(switch(&t), "save-off");
            t.engine.on_exec("save-off", &["Saving is already turned off"]);
            assert_eq!(t.run(&["snapshot", "lab"]).0, 0);
            assert_eq!(switch(&t), "save-on");
        }
    }

    #[test]
    fn saving_that_was_turned_on_again_is_not_doubted() {
        // The answer to `save-off` got lost, but the one to `save-on` says that it was off until now. Not if an
        // earlier run had left it off: then it may be that one's, and this one's `save-off` still to come.
        for earlier in [false, true] {
            let t = with_box();
            let mut ctx = t.ctx();
            ctx.calm_wait.silent = Duration::from_millis(300);
            let mark = t.engine.guest_tmp("i-1").join("propel-box-save-off");
            if earlier {
                write(&mark, "");
            }
            t.engine.on_exec("save-on", &["Automatic saving is now enabled"]);
            t.engine
                .stop_at(r#""save-off""#, ctx.signal, 0, Duration::from_secs(1));
            let (code, _, err) = t.run_with(&ctx, &["snapshot", "lab"]);
            assert_eq!(code, 13, "{err}");
            assert_eq!(
                err.contains("Automatic saving of lab may still be off"),
                earlier,
                "{err}"
            );
            assert_eq!(mark.exists(), earlier, "for the next one to turn it on");
        }
    }

    #[test]
    fn who_waits_after_a_stop_signal_is_told_what_for() {
        let t = with_box();
        let ctx = t.ctx();
        t.engine
            .stop_at(r#""save-off""#, ctx.signal, 2, Duration::from_millis(1500));
        let (code, _, err) = t.run_with(&ctx, &["snapshot", "lab"]);
        assert_eq!(code, 130, "{err}");
        assert!(err.contains(AGAIN_ENDS_IT), "{err}");
        assert!(!err.contains("Automatic saving"), "{err}");
    }

    #[test]
    fn a_silent_runtime_is_not_asked_once_more() {
        let t = with_box();
        let mut ctx = t.ctx();
        ctx.calm_wait.silent = Duration::from_millis(300);
        let late = Duration::from_secs(1);
        t.engine.stop_at(r#""save-off""#, ctx.signal, 0, late);
        t.engine.stop_at(r#""save-on""#, ctx.signal, 0, late);
        let (code, _, err) = t.run_with(&ctx, &["snapshot", "lab"]);
        assert_eq!(code, 13, "{err}");
        assert!(err.contains("lab doesn't say what its server does now"), "{err}");
        assert_eq!(looks(&t), 1, "only at the beginning");
    }

    #[test]
    fn a_stop_signal_does_not_leave_a_server_that_only_seems_to_stop() {
        use crate::signals::{AGAIN, SIGINT};
        const NOTE: &str = r#": > \"$1/asked"#;
        let late = Duration::from_millis(600);
        let asked = |t: &TestEnv| t.engine.guest_tmp("i-1").join("propel-box-hold/asked").exists();
        // While either is on its way, and with nobody waiting for it any longer.
        for at in [r#""stop""#, NOTE] {
            for signal in [SIGINT, SIGINT | AGAIN] {
                let t = with_box();
                with_jdk(&t, "return code: 0");
                tool(&t, "jcmd", "echo 'return code: 0'"); // It takes its time.
                let ctx = t.ctx();
                t.engine.stop_at(at, ctx.signal, signal, late);
                let (code, _, err) = t.run_with(&ctx, &["snapshot", "lab", "--stop"]);
                assert_eq!(code, 130, "{at}: {err}");
                assert!(err.contains("The server of lab was told to stop"), "{at}: {err}");
                std::thread::sleep(late * 2);
                assert_eq!(lines(&t).last().unwrap(), "stop", "{at}: {err}");
                assert!(asked(&t), "{at}: {err}");
            }
        }
        // One that didn't take it goes on, and nothing says otherwise.
        let t = with_box();
        with_jdk(&t, "return code: 0");
        tool(&t, "jcmd", "echo 'return code: 0'");
        t.engine.refuse_line("stop");
        let (code, _, err) = t.run(&["snapshot", "lab", "--stop"]);
        assert_ne!(code, 0, "{err}");
        assert!(!asked(&t) && !waits(&t));
        assert!(err.contains("lab goes on running: nothing was stopped"), "{err}");
    }

    /// Whether [`HOLD`] would keep the files of the box's server.
    fn waits(t: &TestEnv) -> bool {
        t.engine.guest_tmp("i-1").join("propel-box-hold/hold").exists()
    }

    #[test]
    fn a_stop_signal_before_the_stop_leaves_a_box_that_ends_with_its_server() {
        let t = with_box();
        with_jdk(&t, "return code: 0");
        tool(&t, "jcmd", "echo 'return code: 0'");
        let ctx = t.ctx();
        let late = Duration::from_millis(600);
        t.engine
            .stop_at("JVMTI.agent_load", ctx.signal, crate::signals::SIGINT, late);
        let (code, _, err) = t.run_with(&ctx, &["snapshot", "lab", "--stop"]);
        assert_eq!(code, 130, "{err}");
        // The runtime loads the agent all the same.
        let armed = t.engine.guest_tmp("i-1").join("propel-box-hold/armed");
        let is_armed = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(100));
            armed.exists()
        });
        assert!(is_armed && !waits(&t), "{err}");
        assert!(!lines(&t).contains(&"stop".into()), "{err}");
    }

    /// A JDK whose `jcmd` does as if the server had stopped at once.
    fn with_jdk(t: &TestEnv, said: &str) {
        tool(t, "javac", "[ -s Hold.java ]");
        tool(t, "jar", "[ -s manifest ]");
        tool(
            t,
            "jcmd",
            &format!("echo '{said}'; case '{said}' in *' 0') for d; do :; done; : > \"$d/stopped\";; esac"),
        );
    }

    /// A program `name` for the box's scripts, instead of its own.
    fn tool(t: &TestEnv, name: &str, text: &str) {
        let p = t.path("bin").join(name);
        write(&p, format!("#!/bin/sh\nPATH=/usr/bin:/bin\n{text}\n"));
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        t.engine.set_guest_path(&t.path("bin"));
    }

    /// What `tar` says and does in a full box.
    const FULL: &str = "{ echo 'tar: No space left on device' >&2; exit 2; }";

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
        assert_eq!(lines(&t), ["save-all flush", "stop"]);
        // Told to wait before the server is told to stop, as nothing else keeps its files.
        let seen = t.engine.seen_of(EXEC);
        let nth = |has: &dyn Fn(&Value) -> bool| seen.iter().position(|s| has(&s.body)).unwrap();
        let told = nth(&|b| b.to_string().contains(WAIT));
        assert!(told < nth(&|b| b["line"] == "stop"));
        assert!(t.engine.instances().is_empty(), "the box is gone");
        assert!(store(&t).find("net").is_some());
        // Where that can't be done, the server isn't stopped.
        let t = with_box();
        with_jdk(&t, "return code: 102");
        let (code, _, err) = t.run(&["snapshot", "lab", "--stop"]);
        assert_eq!(code, 14, "{err}");
        assert!(err.contains("return code: 102"), "{err}");
        assert!(err.contains("lab goes on running"), "{err}");
        assert!(!lines(&t).contains(&"stop".into()), "{err}");
        // Nor where the agent can't be told to wait.
        let t = with_box();
        tool(&t, "javac", ":");
        tool(&t, "jar", ":");
        let fails = "for d; do :; done; ln -s /nowhere/hold \"$d/hold\"; echo 'return code: 0'";
        tool(&t, "jcmd", fails);
        let (code, _, err) = t.run(&["snapshot", "lab", "--stop"]);
        assert_ne!(code, 0, "{err}");
        assert!(err.contains("lab goes on running"), "{err}");
        assert!(!lines(&t).contains(&"stop".into()), "{err}");
    }

    #[test]
    fn what_fails_after_a_stop_can_be_tried_again() {
        let t = with_box();
        with_jdk(&t, "return code: 0");
        // It only gets full once the server has stopped.
        let stopped = t.engine.guest_tmp("i-1").join("propel-box-hold/stopped");
        tool(
            &t,
            "tar",
            &format!("[ ! -e {} ] || {FULL}\ntar \"$@\"", stopped.display()),
        );
        let (code, _, err) = t.run(&["snapshot", "lab", "--stop"]);
        assert_eq!(code, 14, "{err}");
        assert!(
            err.contains("has stopped, and its files stay in the box for another")
                && err.contains("run the same command again"),
            "{err}"
        );
        assert_eq!(t.engine.instances().len(), 1);
        // The same for a program; and it knows how long ago that was.
        let ago = SystemTime::now() - Duration::from_secs(300);
        let ago = ago.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();
        write(&stopped, ago.to_string());
        let (code, _, err) = t.run(&["snapshot", "lab", "--stop", "--json"]);
        assert_eq!(code, 14, "{err}");
        let v: Value = serde_json::from_str(&err).unwrap();
        let details = &v["error"]["details"];
        assert_eq!(details["server"], "stopped");
        let left = details["files_kept_s"].as_u64().unwrap();
        assert!((540..=600).contains(&left), "{left}");
        assert!(
            v["error"]["hint"]
                .as_str()
                .unwrap()
                .contains("run the same command again"),
            "{v}"
        );
        // Then the archive has another place, too.
        tool(
            &t,
            "tar",
            &format!("case \"$*\" in */i-1/tmp/*) {FULL};; esac\ntar \"$@\""),
        );
        let (code, _, err) = t.run(&["snapshot", "lab", "--stop"]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(lines(&t), ["save-all flush", "stop"], "once");
    }

    #[test]
    fn nothing_is_stopped_before_it_is_known_to_fit() {
        let refused = |t: &TestEnv, why: &str| {
            let (code, _, err) = t.run(&["snapshot", "lab", "--stop"]);
            assert_eq!(code, 14, "{err}");
            assert!(err.contains(why), "{err}");
            assert!(err.contains("lab goes on running: nothing was stopped"), "{err}");
            assert_eq!(lines(t), ["save-all flush"]);
            assert_eq!(store(t).tidy(), 0);
            assert!(store(t).list().unwrap().is_empty());
        };
        // Too little room for the archive.
        let t = with_box();
        with_jdk(&t, "return code: 0");
        tool(&t, "df", "echo 'x 100 100 0 100% /'");
        refused(&t, "lab has only 0 B left in its /tmp");
        // Two names that are one to this disk: it needn't be one that tells upper from lower case.
        let t = with_box();
        with_jdk(&t, "return code: 0");
        tool(&t, "tar", "tar \"$@\" ./ops.json");
        refused(&t, "is there twice");
        // An answer for programs.
        let (_, _, err) = t.run(&["snapshot", "lab", "--stop", "--json"]);
        let v: Value = serde_json::from_str(&err).unwrap();
        assert_eq!(v["error"]["details"]["server"], "running", "{v}");
    }

    #[test]
    fn what_no_recipe_can_have_is_kept_beside() {
        let t = with_box();
        with_jdk(&t, "return code: 0");
        for i in 0..=MAX_FILES {
            write(
                t.engine.server_dir("i-1").join(format!("arena/region/{i}.mca")),
                "x",
            );
        }
        let (code, _, err) = t.run(&["snapshot", "lab", "--stop"]);
        assert_eq!(code, 0, "{err}");
        assert!(t.engine.instances().is_empty());
        assert!(err.contains("Left out arena/region (4001 files"), "{err}");
        let dir = store(&t).dir("lab");
        assert!(dir.join("left-out/arena/region/1.mca").exists());
        assert!(!dir.join("server/arena/region/1.mca").exists());
        assert_eq!(t.run(&["start", "--from", "lab"]).0, 0);
    }

    #[test]
    fn a_stop_signal_after_the_stop_says_what_is_happening() {
        let t = with_box();
        with_jdk(&t, "return code: 0");
        // The server takes its time.
        tool(&t, "jcmd", "echo 'return code: 0'");
        let ctx = t.ctx();
        let stop = t.stop_once_said(&ctx, 2, "the server is stopping");
        let (code, _, err) = t.run_with(&ctx, &["snapshot", "lab", "--stop"]);
        stop.join().unwrap();
        assert_eq!(code, 130, "{err}");
        assert!(err.contains("The server of lab was told to stop"), "{err}");
        assert!(
            err.contains("stay in the box for 15m") && err.contains("run the same command again"),
            "{err}"
        );
        // Again while it is still stopping: that is waited for, and nothing is tried with it.
        let stopped = t.engine.guest_tmp("i-1").join("propel-box-hold/stopped");
        let server = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            write(stopped, "");
        });
        let (code, _, err) = t.run(&["snapshot", "lab", "--stop"]);
        server.join().unwrap();
        assert_eq!(code, 0, "{err}");
        assert_eq!(lines(&t), ["save-all flush", "stop"]);
    }

    #[test]
    fn saving_that_stays_off_is_said() {
        let t = with_box();
        let gone = Reply::status(503, "instance_not_ready", "gone");
        // save-off, save-all flush and the scripts pass.
        for _ in 0..8 {
            t.engine.script_once(EXEC, Reply::pass());
        }
        t.engine.script_once(EXEC, gone);
        let (_, _, err) = t.run(&["snapshot", "lab"]);
        assert!(err.contains("Automatic saving of lab may still be off"), "{err}");
        assert!(err.contains("'propel box exec lab save-on' turns it on"), "{err}");
        let mark = t.engine.guest_tmp("i-1").join("propel-box-save-off");
        assert!(mark.exists(), "for the next one to turn it on");
        t.engine.on_exec("save-off", &["Saving is already turned off"]);
        assert_eq!(t.run(&["snapshot", "lab", "-y"]).0, 0);
        assert_eq!(lines(&t).last().unwrap(), "save-on");
        assert!(!mark.exists());
    }

    #[test]
    fn what_the_server_was_set_to_is_saved() {
        let t = with_box();
        store(&t).keep_recipe(
            "box-paper-1",
            "[server]\ntype = \"paper@1.21.4\"\neula = true\n[server.properties]\npvp = true\n",
        );
        write(
            t.engine.server_dir("i-1").join("server.properties"),
            "level-name=world\nwhite-list=true\npvp=false\nserver-port=25565\n",
        );
        assert_eq!(t.run(&["snapshot", "lab"]).0, 0);
        let text = std::fs::read_to_string(store(&t).recipe("lab")).unwrap();
        let want = "level-name = \"world\"\nwhite-list = true\npvp = false\n";
        assert_eq!(table(&text)["server"]["properties"], table(want).into());
    }

    #[test]
    fn a_password_that_the_server_made_for_itself_is_not_saved() {
        let t = with_box();
        let server = "[server]\ntype = \"paper@1.21.11\"\neula = true\n";
        let own = "[server.properties]\nmanagement-server-secret = \"mine\"\n";
        write(
            t.engine.server_dir("i-1").join("server.properties"),
            "level-name=world\nmanagement-server-secret=mine\n",
        );
        for (recipe, saved) in [(server.to_owned(), false), (format!("{server}{own}"), true)] {
            store(&t).keep_recipe("box-paper-1", &recipe);
            let (code, _, out) = t.run(&["snapshot", "lab", "-y"]);
            assert_eq!(code, 0, "{out}");
            let text = std::fs::read_to_string(store(&t).recipe("lab")).unwrap();
            assert_eq!(text.contains("management-server-secret"), saved, "{text}");
            assert!(!out.contains("management"), "{out}");
        }
    }

    #[test]
    fn a_fabric_server_starts_again_with_another_jar_of_a_mod() {
        let t = with_box();
        t.engine.edit_snapshot(
            "snp_1",
            &json!({"guest": {"server": {"type": "fabric", "version": "1.21.4", "build": 0}}}),
        );
        let server = t.engine.server_dir("i-1");
        std::fs::remove_dir_all(server.join("plugins")).unwrap();
        std::fs::create_dir_all(server.join("mods")).unwrap();
        write(
            server.join("libraries/net/fabricmc/fabric-loader/0.16.9/a.jar"),
            "x",
        );
        let jar = |at: &str| {
            let to = t.path(at);
            let id = r#"{"id": "mymod", "version": "1"}"#;
            crate::plugins::tests::jar(&to, &[("fabric.mod.json", id), ("a/B.class", at)]);
            to
        };
        std::fs::copy(jar("mymod-1.0.jar"), server.join("mods/mymod-1.0.jar")).unwrap();
        let (code, _, err) = t.run(&["snapshot", "lab", "--name", "net"]);
        assert_eq!(code, 0, "{err}");
        let recipe = std::fs::read_to_string(store(&t).recipe("net")).unwrap();
        assert!(recipe.contains("\"fabric@1.21.4+0.16.9\""), "{recipe}");
        let new = jar("mymod-1.1.jar").display().to_string();
        let (code, _, err) = t.run(&["start", "--from", "net", "--plugin", &new]);
        assert_eq!(code, 0, "{err}");
        assert!(
            err.contains("server/mods/mymod-1.0.jar in net is left out"),
            "{err}"
        );
        let sent = t.engine.seen_of("POST /v1/snapshots").pop().unwrap().body;
        assert!(sent.to_string().contains("mymod-1.1.jar"), "{sent}");
        assert!(!sent.to_string().contains("mymod-1.0.jar"), "{sent}");
    }

    #[test]
    fn a_server_jar_of_ones_own_is_saved_too() {
        let t = with_box();
        t.engine
            .edit_snapshot("snp_1", &json!({"guest": {"server": {"build": 0}}}));
        let mine = t.path("mine.jar");
        crate::plugins::tests::jar(&mine, &[("a/B.class", "")]);
        let sha = crate::inputs::sha256_file(&mine).unwrap().0;
        store(&t).keep_recipe(
            "box-paper-1",
            &format!(
                "[server]\ntype = \"paper\"\neula = true\njar = {:?}\nsha256 = {sha:?}\n",
                mine.display().to_string()
            ),
        );
        let saved = || std::fs::read(store(&t).dir("lab").join("server/paper.jar")).unwrap();
        assert_eq!(t.run(&["snapshot", "lab"]).0, 0);
        assert_eq!(saved(), b"paper.jar", "the box's");
        // The runtime patched it, so the box has only what came of it.
        std::fs::remove_file(t.engine.server_dir("i-1").join("paper.jar")).unwrap();
        assert_eq!(t.run(&["snapshot", "lab", "-y"]).0, 0);
        assert_eq!(saved(), std::fs::read(&mine).unwrap());
        write(&mine, "another");
        let (code, _, err) = t.run(&["snapshot", "lab", "-y"]);
        assert_eq!(code, 14, "{err}");
        assert!(err.contains("isn't in the box any more"), "{err}");
        assert!(err.contains("Put it back to "), "{err}");
        // For programs both hints: what is wrong, and where the files are.
        stopped(&t, 90);
        let (_, _, err) = t.run(&["snapshot", "lab", "-y", "--json"]);
        let v: Value = serde_json::from_str(&err).unwrap();
        let hint = v["error"]["hint"].as_str().unwrap();
        assert!(
            hint.starts_with("Put it back to ")
                && hint.contains("for another 13m")
                && hint.contains("propel box cp"),
            "{hint}"
        );
        // What can't be read isn't "gone" or "changed".
        std::fs::remove_file(&mine).unwrap();
        std::fs::create_dir(&mine).unwrap();
        let (code, _, err) = t.run(&["snapshot", "lab", "-y"]);
        assert_eq!(code, 1, "{err}");
        assert!(!err.contains("any more") && err.contains("mine.jar: "), "{err}");
    }

    #[test]
    fn one_that_can_not_be_read_is_not_replaced_unasked() {
        let t = with_box();
        assert_eq!(t.run(&["snapshot", "lab"]).0, 0);
        write(store(&t).dir("lab").join("saved.json"), "{");
        write(store(&t).dir("lab").join("precious"), "x");
        let (code, _, err) = t.run(&["snapshot", "lab"]);
        assert_eq!(code, 14, "{err}");
        assert!(
            err.contains("lab is there already (what it is can't be read)"),
            "{err}"
        );
        assert!(store(&t).dir("lab").join("precious").exists());
        assert_eq!(t.run(&["snapshot", "lab", "-y"]).0, 0);
        assert!(!store(&t).dir("lab").join("precious").exists());
    }

    #[test]
    fn programs_stay_programs_and_are_named() {
        let t = with_box();
        let f = t.engine.server_dir("i-1").join("plugins/Tunnel/agent");
        write(&f, "#!/bin/sh\n");
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (code, _, err) = t.run(&["snapshot", "lab"]);
        assert_eq!(code, 0, "{err}");
        assert!(
            err.contains("Not executable on a new server") && err.contains("plugins/Tunnel/agent"),
            "{err}"
        );
        let saved = store(&t).dir("lab").join("server/plugins/Tunnel/agent");
        let mode = std::fs::metadata(saved).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    /// [`HOLD`] and the scripts around it with a real JDK, on a JVM of our own.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_stopped_jvm_waits_for_its_files() {
        use std::process::{Command, Stdio};
        let has = |tool: &str| Command::new(tool).arg("--help").output().is_ok();
        if !["java", "javac", "jar", "jcmd"].into_iter().all(has) {
            assert!(std::env::var_os("CI").is_none(), "no JDK");
            return;
        }
        // Also when it can't even write that it waits (a full disk; here a folder that is read-only). Only if it is
        // to wait.
        for (writable, waits) in [(true, true), (false, true), (true, false)] {
            let d = tempfile::tempdir().unwrap();
            let held = d.path().join("held");
            write(
                d.path().join("Main.java"),
                "class Main { public static void main(String[] a) throws Exception { System.in.read(); System.exit(0); } }",
            );
            let jvm = Command::new("java")
                .args(["-Xmx64m", "Main.java"])
                .current_dir(d.path())
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            let mut jvm = Killed(jvm);
            // Only that one: this machine may have others.
            let arm = ARM.replace("/proc/[0-9]*", &format!("/proc/{}", jvm.0.id()));
            assert_ne!(arm, ARM);
            let sh = |script: &str, arg: &str| {
                let r = Command::new("sh")
                    .args(["-c", script, "sh"])
                    .args([held.as_os_str(), arg.as_ref()])
                    .output()
                    .unwrap();
                assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
                String::from_utf8(r.stdout).unwrap().trim().to_owned()
            };
            sh(&arm, HOLD);
            // Once is enough.
            sh(&arm, "no Java");
            assert_eq!(sh(LOOK, "1"), "runs");
            if waits {
                write(held.join(Path::new(WAIT).file_name().unwrap()), "");
            }
            sh(ASK, "");
            assert_eq!(sh(LOOK, "1"), "asked");
            let mode = |of: &Path, mode| {
                std::fs::set_permissions(of, std::fs::Permissions::from_mode(mode)).unwrap();
            };
            if !writable {
                mode(&held.join("time"), 0o400);
                mode(&held, 0o500);
            }
            let start = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap();
            drop(jvm.0.stdin.take());
            if !waits {
                let ended = (0..300).find_map(|_| {
                    std::thread::sleep(Duration::from_millis(100));
                    jvm.0.try_wait().unwrap()
                });
                assert!(ended.expect("it waits").success());
                assert_eq!(sh(LOOK, "1"), "asked", "nothing says that its files are there");
                continue;
            }
            if writable {
                let ago: u64 = sh(LOOK, "300").parse().unwrap();
                assert!(ago < 30, "{ago}");
                let since = std::fs::read_to_string(held.join("stopped")).unwrap();
                assert!(since.trim().parse::<u64>().unwrap() >= start.as_secs(), "{since}");
            } else {
                std::thread::sleep(Duration::from_millis(1500));
                mode(&held, 0o700);
            }
            std::thread::sleep(Duration::from_millis(500));
            let ended = jvm.0.try_wait().unwrap();
            assert!(ended.is_none(), "{ended:?}");
        }
    }

    /// A program that ends with the test, also with one that fails.
    #[cfg(target_os = "linux")]
    struct Killed(std::process::Child);

    #[cfg(target_os = "linux")]
    impl Drop for Killed {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn a_stopped_server_waits_as_long_as_is_said() {
        assert!(HOLD.contains(&format!("SECONDS = {};", KEPT.as_secs())));
    }

    /// As a server is that an earlier `--stop` stopped `ago` seconds before.
    fn stopped(t: &TestEnv, ago: u64) {
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap();
        let held = t.engine.guest_tmp("i-1").join("propel-box-hold");
        write(held.join("asked"), "");
        write(held.join("stopped"), format!("{}\n", now.as_secs() - ago));
    }

    #[test]
    fn a_stopped_server_is_seen_without_stop_too() {
        let t = with_box();
        stopped(&t, 300);
        let (code, out, err) = t.run(&["snapshot", "lab", "--json"]);
        assert_eq!(code, 0, "{err}");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["stopped"], true);
        assert!(lines(&t).is_empty(), "its console is gone: {:?}", lines(&t));
        let (code, _, err) = t.run(&["snapshot", "lab", "-y"]);
        assert_eq!(code, 0, "{err}");
        assert!(err.contains("Its server had stopped before"), "{err}");
        assert_eq!(t.engine.instances().len(), 1, "nobody asked to remove it");
    }

    #[test]
    fn what_is_said_of_the_server_is_true() {
        // It was told to stop, by another command.
        let t = with_box();
        let asked = t.engine.guest_tmp("i-1").join("propel-box-hold/asked");
        write(&asked, "");
        let busy = store(&t).begin("i-1", "lab").unwrap();
        let (code, _, err) = t.run(&["snapshot", "lab", "--stop"]);
        assert_eq!(code, 13, "{err}");
        assert!(
            err.contains("The server of lab was told to stop. Once it has"),
            "{err}"
        );
        assert!(!err.contains("goes on running"), "{err}");
        let (_, _, err) = t.run(&["snapshot", "lab", "--stop", "--json"]);
        let v: Value = serde_json::from_str(&err).unwrap();
        assert_eq!(v["error"]["details"]["server"], "stopping", "{v}");
        drop(busy);
        // It has ended, while its worlds were saved.
        let t = with_box();
        for _ in 0..3 {
            t.engine.script_once(EXEC, Reply::pass());
        }
        t.engine.script(
            EXEC,
            Reply::status(404, "not_found", "running instance i-1 (crashed) not found"),
        );
        t.engine.edit_instance("i-1", &json!({"state": "crashed"}));
        for args in [&["snapshot", "lab"][..], &["snapshot", "lab", "--stop"]] {
            let (code, _, err) = t.run(args);
            assert_eq!(code, 14, "{err}");
            assert!(err.contains("lab has ended, and what was in it is gone"), "{err}");
            assert!(
                !err.contains("goes on running") && !err.contains("save-on"),
                "{err}"
            );
        }
        // It doesn't answer.
        t.engine.edit_instance("i-1", &json!({"state": "ready"}));
        let (_, _, err) = t.run(&["snapshot", "lab", "--stop"]);
        assert!(err.contains("lab doesn't say what its server does now"), "{err}");
    }

    #[test]
    fn a_full_tmp_after_the_stop_is_no_end() {
        let t = with_box();
        stopped(&t, 0);
        let tmp = "case \"$*\" in */i-1/tmp/*) echo 'write error' >&2; exit 2;; esac\ntar \"$@\"";
        tool(&t, "tar", tmp);
        // Not if the kernel might end the server for it.
        tool(&t, "grep", "echo 'MemAvailable: 0 kB'");
        let (code, _, err) = t.run(&["snapshot", "lab", "--stop"]);
        assert_eq!(code, 14, "{err}");
        assert!(err.contains("lab has only 0 B left in its memory"), "{err}");
        let last = err.trim_end().lines().last().unwrap();
        assert!(
            last.contains("its files stay in the box for another 1")
                && last.contains("'propel box cp lab:FOLDER .'"),
            "{err}"
        );
        tool(&t, "grep", "echo 'MemAvailable: 100000 kB'");
        assert_eq!(t.run(&["snapshot", "lab", "--stop"]).0, 0);
        assert_eq!(
            std::fs::read_dir(t.engine.guest_tmp("i-1").with_file_name("run"))
                .unwrap()
                .count(),
            0
        );
    }

    #[test]
    fn a_copy_whose_recipe_can_not_be_used_replaces_nothing() {
        let t = with_box();
        let keep = |eula| {
            let text = format!("[server]\ntype = \"paper@1.21.4\"\neula = {eula}\n");
            store(&t).keep_recipe("box-paper-1", &text);
        };
        keep(true);
        assert_eq!(t.run(&["snapshot", "lab"]).0, 0);
        let was = store(&t).mark("lab");
        keep(false);
        let (code, _, err) = t.run(&["snapshot", "lab", "-y"]);
        assert_eq!(code, 14, "{err}");
        assert!(err.contains("The recipe of this copy can't be used: "), "{err}");
        assert_eq!(store(&t).mark("lab"), was);
    }

    #[test]
    fn another_name_that_is_being_read_holds_up_nothing() {
        let t = with_box();
        assert_eq!(t.run(&["snapshot", "lab", "--name", "b"]).0, 0);
        let (_, held) = store(&t).get("b").unwrap();
        assert!(held.is_some());
        let start = Instant::now();
        assert_eq!(t.run(&["snapshot", "lab", "--name", "new"]).0, 0);
        assert!(start.elapsed() < Duration::from_secs(30));
        drop(held);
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
    fn what_a_new_server_writes_the_same_is_not_in_the_recipe() {
        let t = with_box();
        let server = t.engine.server_dir("i-1");
        let recipe = || std::fs::read_to_string(store(&t).recipe("lab")).unwrap();
        for f in [
            "help.yml",
            "permissions.yml",
            "plugins/Shop/help.yml",
            "commands.yml",
        ] {
            write(server.join(f), "");
        }
        assert_eq!(t.run(&["snapshot", "lab"]).0, 0);
        let has = |f: &str| recipe().contains(&format!("\ndest = \"{f}\""));
        assert!(!has("help.yml") && !has("permissions.yml"));
        assert!(has("plugins/Shop/help.yml") && has("commands.yml"));
        assert!(
            store(&t).dir("lab").join("server/help.yml").exists(),
            "still there to look at"
        );
        // Who changes one there finds how to add it. That is only a comment, which makes no other snapshot.
        let sent = || {
            assert_eq!(t.run(&["start", "--from", "lab"]).0, 0);
            t.engine.seen_of("POST /v1/snapshots").pop().unwrap().body
        };
        let own = sent();
        let as_written = recipe();
        let (used, how) = as_written
            .split_once("\n# The server writes help.yml itself")
            .unwrap();
        assert!(
            how.contains("# The server writes permissions.yml itself"),
            "{how}"
        );
        std::fs::write(store(&t).recipe("lab"), used).unwrap();
        assert_eq!(sent()["name"], own["name"]);
        assert!(!own.to_string().contains("\"help.yml"), "{own}");
        let added = as_written
            .replace("# [[", "[[")
            .replace("# dest", "dest")
            .replace("# src", "src");
        std::fs::write(store(&t).recipe("lab"), added).unwrap();
        write(
            store(&t).dir("lab").join("server/help.yml"),
            "ignore-plugins: [All]\n",
        );
        let changed = sent();
        assert_ne!(changed["name"], own["name"]);
        for f in ["help.yml", "permissions.yml"] {
            assert!(changed.to_string().contains(&format!("\"{f}")), "{f}: {changed}");
        }
        // Whatever somebody has put there goes along, and the line says what that costs.
        write(server.join("help.yml"), "# my notes\n");
        write(server.join("permissions.yml"), "\n");
        assert_eq!(t.run(&["snapshot", "lab", "-y"]).0, 0);
        assert!(has("help.yml") && has("permissions.yml"));
        assert!(!recipe().contains("# [[files]]"), "nothing to say");
        let why = "the server reads help.yml once, as its plugins run";
        t.engine
            .set_layering(json!({"used": false, "reason": "server_files", "detail": why}));
        let (code, _, err) = t.run(&["start", "--from", "lab"]);
        assert_eq!(code, 0, "{err}");
        assert!(err.contains(&format!("Built as a whole: {why}")), "{err}");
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
        // Its plugins had their files before: one start is enough.
        let recipe = sent["recipe"].as_str().unwrap();
        assert!(recipe.contains("dest = \"plugins/Shop/") && recipe.contains("bake = false"));
        assert!(!err.contains("starts twice"), "{err}");
        // For another version it isn't, and a snapshot that is there has no start.
        for (snapshot, said) in [("built", true), ("cached", false)] {
            let (code, _, err) = t.run(&["start", "purpur@1.21.4", "--from", "net"]);
            assert_eq!(code, 0, "{err}");
            let why = "The server starts twice for its snapshot, the first time with a network: \
                       the server that was saved is paper@1.21.4,";
            assert_eq!(err.contains(why), said, "{snapshot}: {err}");
        }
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
        // Its propel.toml is no file of the user's: more memory is a matter of --mem.
        let failed = json!({"event": "error", "error": {"code": "boot_failed", "retryable": false,
            "message": "out of memory; set a larger `memory_mib` under [vm] in propel.toml",
            "details": {"lacked_memory": true}}});
        t.engine.script_once(
            "POST /v1/snapshots",
            crate::testkit::Reply::stream(&[&failed.to_string()]),
        );
        let (_, _, err) = t.run(&["start", "--from", "net"]);
        assert!(err.contains("Give the server more memory with --mem"), "{err}");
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
        // A saved one's recipe is a `propel.toml` like others.
        let file = store(&t).recipe("net");
        let text = std::fs::read_to_string(&file).unwrap();
        write(file, format!("{text}\n[dev]\nport = 25580\n"));
        let (code, _, err) = t.run(&["start", "--from", "net"]);
        assert!(code == 0 && err.contains("cache hit"), "{err}");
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
        assert!(store(&t).list().unwrap().is_empty());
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
        tool(
            &t,
            "tar",
            "tar \"$@\"\necho 'tar: ./ops.json: file changed as we read it' >&2\nexit 1",
        );
        let (code, _, err) = t.run(&["snapshot", "lab"]);
        assert_eq!(code, 0, "{err}");
        assert!(err.contains("maybe not whole: ops.json"), "{err}");
        // An answer that isn't the script's.
        tool(&t, "tar", "exit 0");
        assert_ne!(t.run(&["snapshot", "lab", "-y"]).0, 0);
        assert!(store(&t).find("lab").is_some(), "the old one stays");
        let wrong = json!({"status": 0, "stdout": "x", "stderr": ""});
        t.engine.script(EXEC, Reply::json(200, &wrong));
        assert_eq!(t.run(&["snapshot", "lab", "-y"]).0, 1);
    }
}
