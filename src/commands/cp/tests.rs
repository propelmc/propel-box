//! Tests of `cp`. The fake runtime really runs its scripts (`testkit.rs`), so these need the tools
//! a Unix host has; what needs none runs everywhere.

use super::*;
use crate::testkit::{Reply, TestEnv};

/// A box `b1` (`i-1`).
fn with_box() -> TestEnv {
    let t = TestEnv::new();
    t.engine.add_snapshot("snp_1", "box-paper-1");
    t.engine.add_instance("i-1", "b1", "snp_1");
    t
}

const EXEC: &str = "POST /v1/instances/i-1/exec";

#[test]
fn sides() {
    // As text: two paths are equal although one ends in a slash.
    let here = |s: &str, contents, slash| {
        let path = format!("{:?}", PathBuf::from(s));
        format!("here {path} {contents} {slash}")
    };
    let boxed = |name: &str, path: &str, contents, slash| format!("{name} {path:?} {contents} {slash}");
    let said = |s: &str, os| match side(s, os).unwrap() {
        Side::Here(p) => format!("here {:?} {} {}", p.path, p.contents, p.slash),
        Side::Box(name, p) => format!("{name} {:?} {} {}", p.path, p.contents, p.slash),
    };
    let linux = |s: &str| said(s, Os::Linux);
    assert_eq!(linux("a/b"), here("a/b", false, false));
    assert_eq!(linux("a/b/"), here("a/b", false, true));
    assert_eq!(linux("a/b//./"), here("a/b", false, true));
    assert_eq!(linux("a/."), here("a", true, false));
    assert_eq!(linux("a/.."), here("a/..", false, false));
    assert_eq!(linux("."), here(".", true, false));
    assert_eq!(linux("./"), here(".", false, true));
    assert_eq!(linux("/"), here("/", false, true));
    assert_eq!(linux("/."), here("/", true, false));
    assert_eq!(linux("a."), here("a.", false, false));
    // What makes it a path here stays: on Windows `a:b` alone is another.
    assert_eq!(linux("./a:b"), here("./a:b", false, false));
    assert_eq!(linux("./a:/"), here("./a:", false, true));
    assert_eq!(linux(r"a\b:c"), here(r"a\b:c", false, false));
    assert_eq!(linux("lab:world"), boxed("lab", "world", false, false));
    assert_eq!(linux("lab:./a//b/"), boxed("lab", "a/b", false, true));
    assert_eq!(linux("lab:a/."), boxed("lab", "a", true, false));
    assert_eq!(linux("lab:a:b"), boxed("lab", "a:b", false, false));
    // The server directory itself.
    assert_eq!(linux("lab:"), boxed("lab", "", true, true));
    assert_eq!(linux("lab:."), boxed("lab", "", true, false));
    // A drive letter only on Windows.
    assert_eq!(linux("c:x"), boxed("c", "x", false, false));
    let windows = |s: &str| said(s, Os::Windows);
    assert_eq!(windows("c:x"), here("c:x", false, false));
    assert_eq!(windows(r"C:\x\"), here(r"C:\x", false, true));
    assert_eq!(windows(r"C:\"), here(r"C:\", false, true));
    assert_eq!(windows(r"C:\."), here(r"C:\", true, false));
    assert_eq!(windows(r"x\."), here("x", true, false));
    assert_eq!(windows("lab:x"), boxed("lab", "x", false, false));
    assert_eq!(windows("1:x"), boxed("1", "x", false, false));
    for bad in ["lab:/etc", "lab:../x", "lab:a/../../x", r"lab:a\b", ":x", ""] {
        assert_eq!(side(bad, Os::Linux).unwrap_err().exit_code(), 14, "{bad}");
    }
}

#[test]
fn exactly_one_side_is_a_box() {
    let t = with_box();
    let (code, _, err) = t.run(&["cp", "b1:x", "b1:y"]);
    assert_eq!(code, 14);
    assert!(err.contains("both in a box"), "{err}");
    let (code, _, err) = t.run(&["cp", "x", "./b1:y"]);
    assert_eq!(code, 14);
    assert!(err.contains("Neither SRC nor DEST is in a box"), "{err}");
    assert_eq!(t.run(&["cp", "x"]).0, 14);
    assert!(t.engine.seen_of(EXEC).is_empty());
}

#[test]
fn where_it_goes() {
    use Kind::{File as AFile, Folder as AFolder, Nothing, Other};
    use Source::{Contents, File, Folder};
    // A file or folder SRC, all of it: as DEST, or into it.
    for src in [File, Folder] {
        assert_eq!(src.under_own_name(AFolder, false), Ok(true));
        assert_eq!(src.under_own_name(Nothing, false), Ok(false));
        assert_eq!(src.under_own_name(Nothing, true), Ok(true));
        assert_eq!(src.under_own_name(Other, false), Err(NOT_PLAIN));
    }
    assert_eq!(File.under_own_name(AFile, false), Ok(false));
    assert_eq!(File.under_own_name(AFile, true), Err(NO_FOLDER));
    assert_eq!(Folder.under_own_name(AFile, false), Err(NO_FOLDER));
    // What is in a folder.
    assert_eq!(Contents.under_own_name(AFolder, false), Ok(false));
    assert_eq!(Contents.under_own_name(Nothing, true), Ok(false));
    assert_eq!(Contents.under_own_name(AFile, false), Err(NO_FOLDER));
    assert_eq!(Folder.in_the_way(AFolder), None);
    assert_eq!(File.in_the_way(AFile), None);
    assert_eq!(File.in_the_way(Nothing), None);
    assert_eq!(Folder.in_the_way(AFile), Some(NO_FOLDER));
    assert!(File.in_the_way(AFolder).is_some());
    assert_eq!(File.in_the_way(Other), Some(NOT_PLAIN));
}

#[test]
fn a_box_without_debug_exec_says_so() {
    let t = with_box();
    t.engine.edit_instance("i-1", &json!({"debug_exec": false}));
    let (code, _, err) = t.run(&["cp", "b1:server.properties", "."]);
    assert_eq!(code, 13, "{err}");
    assert!(err.contains("Copying needs a box with debug_exec"), "{err}");
    assert!(err.contains("[snapshot] in its recipe"), "{err}");
    assert!(!err.contains("propel doctor"), "{err}");
}

#[test]
fn what_the_runtime_refuses_is_said() {
    let t = with_box();
    // A name or id nobody has, and another's server.
    assert_eq!(t.run(&["cp", "nope:x", "."]).0, 14);
    // A step that takes too long.
    t.engine.script(
        EXEC,
        Reply::status(408, "timeout", "sh still running after 60000 ms; killed"),
    );
    let (code, _, err) = t.run(&["cp", "b1:x", "."]);
    assert_eq!(code, 10, "{err}");
    assert!(err.contains("couldn't look at the path within 1m00s"), "{err}");
    t.engine.script(
        EXEC,
        Reply::status(500, "guest_crashed", "the server JVM is gone"),
    );
    assert_eq!(t.run(&["cp", "b1:x", "."]).0, 11);
    // An answer that isn't the script's.
    t.engine.script(
        EXEC,
        Reply::json(200, &json!({"status": 0, "stdout": "", "stderr": ""})),
    );
    let (code, _, err) = t.run(&["cp", "b1:x", "."]);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("isn't what was asked for"), "{err}");
}

#[test]
fn a_failed_script_shows_its_last_lines() {
    let r = ShellExecResponse {
        status: 1,
        stdout: String::new(),
        stderr: format!(
            "{}\n\x1b[31mtar: a: Cannot write: No space left on device\x07\n",
            "noise\n".repeat(9)
        ),
    };
    let e = failed("put the files at b1:a", &r);
    assert_eq!(e.exit_code(), 14);
    assert_eq!(e.message, "The box couldn't put the files at b1:a");
    assert_eq!(e.detail.len(), 5);
    assert_eq!(e.detail[4], "tar: a: Cannot write: No space left on device");
    assert!(e.hint.unwrap().contains("tmp_mib"));
}

#[cfg(unix)]
mod shell {
    use super::*;
    use serde_json::Value;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    fn write(p: impl AsRef<Path>, data: impl AsRef<[u8]>) {
        let p = p.as_ref();
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, data).unwrap();
    }

    fn read(p: impl AsRef<Path>) -> Vec<u8> {
        std::fs::read(p.as_ref()).unwrap_or_else(|e| panic!("{}: {e}", p.as_ref().display()))
    }

    /// Every path under `root`, with what is in each file (`None`: a folder).
    fn tree_of(root: &Path) -> Vec<(String, Option<Vec<u8>>)> {
        let mut out = Vec::new();
        let mut dirs = vec![root.to_path_buf()];
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(&d).unwrap() {
                let p = e.unwrap().path();
                let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
                if p.is_dir() {
                    out.push((rel, None));
                    dirs.push(p);
                } else if p.is_file() {
                    out.push((rel, Some(read(&p))));
                } else {
                    // A pipe: reading it would wait for a writer.
                    out.push((rel, Some(b"special".to_vec())));
                }
            }
        }
        out.sort();
        out
    }

    /// Nothing of a copy is left: not here, not in the guest.
    fn clean(t: &TestEnv) {
        for dir in [t.engine.guest_tmp("i-1"), t.path("tmp")] {
            assert_eq!(tree_of(&dir), [], "{}", dir.display());
        }
        let server = tree_of(&t.engine.server_dir("i-1"));
        assert!(
            !server.iter().any(|(p, _)| p.contains(".propel-box")),
            "{server:?}"
        );
    }

    /// Runs `cp src dest`, both in place of `{}` for the test directory; it must pass.
    fn cp(t: &TestEnv, src: &str, dest: &str) -> Value {
        let dir = t.dir.path().to_str().unwrap();
        let (src, dest) = (src.replace("{}", dir), dest.replace("{}", dir));
        let (code, out, err) = t.run(&["cp", &src, &dest, "--json"]);
        assert_eq!(code, 0, "{src} {dest}: {err}");
        clean(t);
        serde_json::from_str(&out).unwrap()
    }

    fn cp_fails(t: &TestEnv, src: &str, dest: &str) -> String {
        let dir = t.dir.path().to_str().unwrap();
        let (code, _, err) = t.run(&["cp", &src.replace("{}", dir), &dest.replace("{}", dir)]);
        assert_eq!(code, 14, "{src} {dest}: {err}");
        clean(t);
        err
    }

    /// Bytes that don't compress, of every value.
    fn noise(n: usize) -> Vec<u8> {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 32) as u8
            })
            .collect()
    }

    #[test]
    fn a_file_in_and_out() {
        let t = with_box();
        let server = t.engine.server_dir("i-1");
        write(t.path("lines.yml"), "lines: 1\n");
        let v = cp(&t, "{}/lines.yml", "b1:plugins/MyPlugin/lines.yml");
        assert_eq!(
            v,
            json!({"box": "b1", "from": t.path("lines.yml").to_str(), "files": 1, "bytes": 9,
                   "to": "b1:plugins/MyPlugin/lines.yml", "warnings": []})
        );
        assert_eq!(read(server.join("plugins/MyPlugin/lines.yml")), b"lines: 1\n");

        // Over what is there: another file in its place, not the same one written anew.
        let before = std::fs::metadata(server.join("plugins/MyPlugin/lines.yml")).unwrap();
        write(t.path("lines.yml"), "lines: 2\n");
        cp(&t, "{}/lines.yml", "b1:plugins/MyPlugin");
        let after = std::fs::metadata(server.join("plugins/MyPlugin/lines.yml")).unwrap();
        assert_ne!(before.ino(), after.ino());
        assert_eq!(after.permissions().mode() & 0o777, 0o644);
        assert_eq!(read(server.join("plugins/MyPlugin/lines.yml")), b"lines: 2\n");

        // Out, under a new name and its own, into folders that aren't there yet.
        let v = cp(&t, "b1:plugins/MyPlugin/lines.yml", "{}/a/b/new.yml");
        assert_eq!(v["to"], t.path("a/b/new.yml").to_str().unwrap());
        assert_eq!(read(t.path("a/b/new.yml")), b"lines: 2\n");
        cp(&t, "b1:plugins/MyPlugin/lines.yml", "{}/c/");
        assert_eq!(read(t.path("c/lines.yml")), b"lines: 2\n");
        // Into the server directory itself.
        cp(&t, "{}/lines.yml", "b1:");
        assert_eq!(read(server.join("lines.yml")), b"lines: 2\n");
    }

    #[test]
    fn people_see_what_was_copied() {
        let t = with_box();
        write(t.path("x"), vec![0; 2048]);
        let x = t.path("x").display().to_string();
        let (code, out, err) = t.run(&["cp", &x, "b1:new/"]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, "");
        assert!(err.contains("Copied 1 file (2.0 KiB) to b1:new/x "), "{err}");
        assert!(!err.contains("Copying"), "no progress off a terminal: {err}");
        // How far it is shows with the spinner's next turn, so the box takes longer than one.
        t.engine.set_shell_delay(3 * crate::ui::SPINNER_INTERVAL);
        let mut ctx = t.ctx();
        ctx.stderr_tty = true;
        let (code, _, err) = t.run_with(&ctx, &["cp", &x, "b1:new/"]);
        assert_eq!(code, 0, "{err}");
        assert!(err.contains("Copying into b1"), "{err}");
        assert!(err.contains("0 B of "), "{err}");
        t.engine.set_shell_delay(std::time::Duration::ZERO);
        let (_, _, err) = t.run(&["cp", &x, "b1:new/", "--quiet"]);
        assert_eq!(err, "");
    }

    #[test]
    fn a_folder_goes_in_as_docker_cp_puts_it() {
        let t = with_box();
        let server = t.engine.server_dir("i-1");
        write(t.path("conf/a.yml"), "a");
        write(t.path("conf/sub/b.yml"), "b");
        std::fs::create_dir_all(t.path("conf/empty")).unwrap();
        let conf = tree_of(&t.path("conf"));

        // DEST isn't there: it is the new name.
        let v = cp(&t, "{}/conf", "b1:plugins/New");
        assert_eq!((&v["files"], &v["bytes"]), (&json!(2), &json!(2)));
        assert_eq!(v["to"], "b1:plugins/New");
        assert_eq!(tree_of(&server.join("plugins/New")), conf);
        // It is: into it, under its own name.
        assert_eq!(cp(&t, "{}/conf/", "b1:plugins/New")["to"], "b1:plugins/New/conf");
        assert_eq!(tree_of(&server.join("plugins/New/conf")), conf);
        // It ends in '/': the same, though it isn't there.
        assert_eq!(cp(&t, "{}/conf", "b1:made/")["to"], "b1:made/conf");
        // What is in it; other files there stay.
        write(server.join("in/other"), "mine");
        write(server.join("in/a.yml"), "old");
        assert_eq!(cp(&t, "{}/conf/.", "b1:in")["to"], "b1:in");
        let mut want = conf.clone();
        want.push(("other".into(), Some(b"mine".to_vec())));
        want.sort();
        assert_eq!(tree_of(&server.join("in")), want);
        // `..` goes by the name it resolves to.
        assert_eq!(cp(&t, "{}/conf/sub/..", "b1:in")["to"], "b1:in/conf");
    }

    #[test]
    fn a_folder_comes_out_as_docker_cp_puts_it() {
        let t = with_box();
        let server = t.engine.server_dir("i-1");
        write(server.join("world/level.dat"), "level");
        write(server.join("world/region/r.0.0.mca"), "chunk");
        std::fs::create_dir_all(server.join("world/empty")).unwrap();
        let world = tree_of(&server.join("world"));
        assert_eq!(cp(&t, "b1:world", "{}/out")["files"], 2);
        assert_eq!(tree_of(&t.path("out")), world);
        assert_eq!(
            cp(&t, "b1:world", "{}/out")["to"],
            t.path("out/world").to_str().unwrap()
        );
        assert_eq!(tree_of(&t.path("out/world")), world);
        cp(&t, "b1:world/.", "{}/flat");
        assert_eq!(tree_of(&t.path("flat")), world);
        // The whole server directory.
        cp(&t, "b1:", "{}/all");
        assert_eq!(tree_of(&t.path("all/world")), world);
        // An empty folder.
        let v = cp(&t, "b1:world/empty", "{}/none");
        assert_eq!((&v["files"], &v["bytes"]), (&json!(0), &json!(0)));
        assert!(t.path("none").is_dir());
    }

    #[test]
    fn any_name_and_any_content_survives() {
        let t = with_box();
        let server = t.engine.server_dir("i-1");
        let names = [
            "with space",
            "-rf",
            "--help",
            "it's \"quoted\"",
            "$(touch pwned) `id` $HOME",
            "new\nline",
            "tab\tand*?[x]",
            "ünïcødé",
            // Not `a:b`: BSD's tar takes a single letter for a drive, and drops it.
            "10:30",
        ];
        for (i, n) in names.iter().enumerate() {
            write(t.path("odd").join(n), format!("{i}"));
            write(t.path("odd").join(format!("dir {i} {n}")).join(n), format!("{i}"));
        }
        write(t.path("odd/empty"), "");
        let odd = tree_of(&t.path("odd"));
        cp(&t, "{}/odd", "b1:odd");
        assert_eq!(tree_of(&server.join("odd")), odd);
        cp(&t, "b1:odd", "{}/back");
        assert_eq!(tree_of(&t.path("back")), odd);
        // Each by itself, as SRC and in DEST.
        for (i, n) in names.iter().enumerate() {
            let dest = format!("one\n $x/{n}");
            cp(&t, &format!("{{}}/odd/{n}"), &format!("b1:{dest}"));
            assert_eq!(read(server.join(&dest)), format!("{i}").as_bytes());
            cp(&t, &format!("b1:{dest}"), &format!("{{}}/again/{n}"));
            assert_eq!(read(t.path("again").join(n)), format!("{i}").as_bytes());
        }
        cp(&t, "{}/odd/empty", "b1:empty");
        assert_eq!(read(server.join("empty")), b"");
        assert!(!server.join("pwned").exists());
    }

    #[test]
    fn more_than_a_request_holds_goes_in_parts() {
        let t = with_box();
        let server = t.engine.server_dir("i-1");
        let big = noise(PIECE * PIECES * 2 + 12_345);
        write(t.path("big"), &big);
        cp(&t, "{}/big", "b1:big");
        assert!(read(server.join("big")) == big);
        let sent = t.engine.seen_of(EXEC);
        let appends: Vec<usize> = sent
            .iter()
            .map(|s| s.body["argv"].as_array().unwrap())
            .filter(|a| a[2] == APPEND)
            .map(Vec::len)
            .collect();
        assert_eq!(appends.len(), 3);
        assert_eq!(appends[0], 5 + PIECES, "sh -c script sh archive, then the pieces");
        cp(&t, "b1:big", "{}/back");
        assert!(read(t.path("back")) == big);
        // Every byte is asked for once, in order, and none past the end.
        let mut next = 1;
        let reads = reads(&t);
        for (from, n) in &reads {
            assert_eq!(*from, next);
            assert!(*n > 0 && *n <= READ);
            next += n;
        }
        let (last, full) = reads.split_last().unwrap();
        assert!(full.len() > 1 && full.iter().all(|(_, n)| *n == READ));
        assert!(last.1 < READ);
    }

    /// What `cp` asked for of the archives so far: from which byte on, and how many.
    fn reads(t: &TestEnv) -> Vec<(u64, u64)> {
        t.engine
            .seen_of(EXEC)
            .iter()
            .map(|s| s.body["argv"].as_array().unwrap().clone())
            .filter(|a| a[2] == READ_AT)
            .map(|a| {
                [&a[5], &a[6]]
                    .map(|n| n.as_str().unwrap().parse().unwrap())
                    .into()
            })
            .collect()
    }

    /// Puts a program before the guest's own of that name.
    fn program(t: &TestEnv, name: &str, script: &str) {
        let p = t.path("bin").join(name);
        write(&p, format!("#!/bin/sh\n{script}\n"));
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        t.engine.set_guest_path(&t.path("bin"));
    }

    #[test]
    fn a_full_tmp_keeps_nothing_in_the_box() {
        let t = with_box();
        write(t.engine.server_dir("i-1").join("dir/x"), "content");
        let tmp = t.engine.guest_tmp("i-1");
        let mode = |m| std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(m)).unwrap();
        // Whatever is wrong there.
        mode(0o500);
        cp(&t, "b1:dir/x", "{}/file");
        cp(&t, "b1:dir", "{}/folder");
        assert_eq!(read(t.path("file")), b"content");
        assert_eq!(read(t.path("folder/x")), b"content");
        // But the server's memory comes first.
        program(&t, "grep", "echo 'MemAvailable: 0 kB'");
        let err = cp_fails(&t, "b1:dir", "{}/other");
        mode(0o700);
        assert!(err.contains("has only 0 B left in its memory"), "{err}");
        assert!(err.contains("Copy less at once"), "{err}");
    }

    #[test]
    fn an_archive_of_exactly_one_read_is_read_once() {
        let t = with_box();
        write(t.engine.server_dir("i-1").join("x"), "content");
        for (len, want) in [
            (READ, vec![(1, READ)]),
            (READ + 1, vec![(1, READ), (READ + 1, 1)]),
        ] {
            // What follows the end of a gzipped file is nothing to gunzip.
            let pad = format!(
                "{{ /usr/bin/gzip \"$@\"; head -c {len} /dev/zero; }} | head -c {len}; cat > /dev/null"
            );
            program(&t, "gzip", &pad);
            let had = reads(&t).len();
            cp(&t, "b1:x", "{}/x");
            assert_eq!(read(t.path("x")), b"content");
            assert_eq!(reads(&t)[had..], want);
        }
    }

    #[test]
    fn executables_stay_so() {
        let t = with_box();
        let server = t.engine.server_dir("i-1");
        let exec = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o100 != 0;
        write(t.path("bin/run.sh"), "#!/bin/sh");
        write(t.path("bin/data"), "x");
        std::fs::set_permissions(t.path("bin/run.sh"), std::fs::Permissions::from_mode(0o700)).unwrap();
        cp(&t, "{}/bin", "b1:bin");
        cp(&t, "{}/bin/run.sh", "b1:one.sh");
        assert!(exec(&server.join("bin/run.sh")) && exec(&server.join("one.sh")));
        assert!(!exec(&server.join("bin/data")));
        cp(&t, "b1:bin", "{}/back");
        cp(&t, "b1:one.sh", "{}/one.sh");
        assert!(exec(&t.path("back/run.sh")) && exec(&t.path("one.sh")));
        assert!(!exec(&t.path("back/data")));
        // Its owner's right counts, in a folder and by itself.
        std::fs::set_permissions(server.join("bin/data"), std::fs::Permissions::from_mode(0o611)).unwrap();
        cp(&t, "b1:bin/data", "{}/data");
        cp(&t, "b1:bin/.", "{}/again");
        assert!(!exec(&t.path("data")) && !exec(&t.path("again/data")));
    }

    #[test]
    fn a_symlinked_folder_in_the_box_stays() {
        let t = with_box();
        let server = t.engine.server_dir("i-1");
        write(t.path("dir/link/x"), "new");
        write(t.path("dir/link/sub/z"), "new");
        write(server.join("real/x"), "old");
        write(server.join("real/y"), "y");
        std::fs::create_dir(server.join("dir")).unwrap();
        symlink("../real", server.join("dir/link")).unwrap();
        symlink("dir", server.join("other")).unwrap();
        cp(&t, "{}/dir", "b1:");
        let real = || tree_of(&server.join("real"));
        let want = |new: &str| {
            let file = |s: &str| Some(s.as_bytes().to_vec());
            vec![
                ("sub".to_owned(), None),
                ("sub/z".to_owned(), file(new)),
                ("x".to_owned(), file(new)),
                ("y".to_owned(), file("y")),
            ]
        };
        assert_eq!(real(), want("new"));
        // DEST itself, and a folder above it.
        write(t.path("dir/link/x"), "2");
        write(t.path("dir/link/sub/z"), "2");
        cp(&t, "{}/dir/.", "b1:other");
        assert_eq!(real(), want("2"));
        cp(&t, "{}/dir/link/.", "b1:other/link/");
        assert_eq!(real(), want("2"));
        for link in ["dir/link", "other"] {
            assert!(server.join(link).is_symlink(), "{link}");
        }
    }

    #[test]
    fn nothing_is_replaced_when_something_is_in_the_way() {
        let t = with_box();
        let server = t.engine.server_dir("i-1");
        write(t.path("dir/a"), "new");
        write(t.path("dir/file/x"), "new");
        write(t.path("dir/folder"), "new");
        write(server.join("dir/a"), "old");
        write(server.join("dir/file"), "old");
        write(server.join("dir/folder/x"), "old");
        let before = tree_of(&server);
        let e = cp_fails(&t, "{}/dir", "b1:");
        for name in ["./file", "./folder"] {
            let why = format!("{name} is a folder on one side and a file on the other");
            assert!(e.contains(&why), "{e}");
        }
        assert_eq!(tree_of(&server), before);
    }

    #[test]
    fn odd_names_go_in_beside_what_is_there() {
        let t = with_box();
        let server = t.engine.server_dir("i-1");
        // None that starts with a backslash: macOS's tar takes that off.
        let names = [
            "-rf",
            "a b",
            "[x]",
            "*",
            "$(id)",
            "a\\b",
            "'\"",
            "new\nline",
            ".hidden",
            "é",
        ];
        for name in names {
            write(t.path("dir").join(name).join(name), name);
            write(server.join("dir").join(name).join("mine"), "mine");
        }
        cp(&t, "{}/dir", "b1:");
        for name in names {
            assert_eq!(read(server.join("dir").join(name).join(name)), name.as_bytes());
            assert_eq!(read(server.join("dir").join(name).join("mine")), b"mine");
        }
    }

    /// macOS has no such names.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_that_is_not_utf8_survives() {
        use std::os::unix::ffi::OsStrExt;
        let t = with_box();
        let odd = std::ffi::OsStr::from_bytes(b"a\xffb");
        write(t.path("odd").join(odd), "x");
        cp(&t, "{}/odd", "b1:odd");
        assert_eq!(read(t.engine.server_dir("i-1").join("odd").join(odd)), b"x");
        cp(&t, "b1:odd", "{}/back");
        assert_eq!(read(t.path("back").join(odd)), b"x");
    }

    #[test]
    fn what_is_missing_or_in_the_way_is_refused() {
        let t = with_box();
        let server = t.engine.server_dir("i-1");
        write(t.path("file"), "f");
        write(t.path("dir/x"), "x");
        write(server.join("file"), "f");
        write(server.join("dir/x"), "x");
        write(server.join("dir/file/x"), "x");
        write(server.join("dir/dir"), "x");
        write(t.path("into/file/x"), "x");
        write(t.path("into/dir"), "x");
        let before = (tree_of(&server), tree_of(t.dir.path()));
        for (src, dest, why) in [
            ("{}/none", "b1:x", "There is no"),
            ("b1:none", "{}/x", "There is no b1:none"),
            ("{}/file/", "b1:x", "is a file, not a folder"),
            ("{}/file/.", "b1:x", "is a file, not a folder"),
            ("b1:file/", "{}/x", "b1:file is a file, not a folder"),
            ("{}/dir", "b1:file", "b1:file is a file, not a folder"),
            ("{}/file", "b1:file/", "b1:file is a file, not a folder"),
            ("b1:dir", "{}/file", "is a file, not a folder"),
            ("b1:file", "{}/file/", "is a file, not a folder"),
            ("{}/file", "b1:dir", "b1:dir/file is a folder, not a file"),
            ("{}/dir", "b1:dir", "b1:dir/dir is a file, not a folder"),
            ("b1:file", "{}/into", "is a folder, not a file"),
            ("b1:dir", "{}/into", "is a file, not a folder"),
        ] {
            let err = cp_fails(&t, src, dest);
            assert!(err.contains(why), "{src} {dest}: {err}");
        }
        // Only the box's own tools find this one: a file where a folder must be made.
        let err = cp_fails(&t, "{}/file", "b1:file/sub/x");
        assert!(
            err.contains("The box couldn't put the files at b1:file/sub/x"),
            "{err}"
        );
        assert!(err.contains("mkdir"), "{err}");
        assert_eq!((tree_of(&server), tree_of(t.dir.path())), before);
    }

    #[test]
    fn symlinks_and_special_files() {
        let t = with_box();
        let server = t.engine.server_dir("i-1");
        // Into a box: refused inside a folder, followed when named itself.
        write(t.path("dir/x"), "x");
        symlink("x", t.path("dir/link")).unwrap();
        let err = cp_fails(&t, "{}/dir", "b1:dir");
        assert!(
            err.contains("link is not a file or directory (a symlink?)"),
            "{err}"
        );
        assert!(!server.join("dir").exists());
        cp(&t, "{}/dir/link", "b1:followed");
        assert_eq!(read(server.join("followed")), b"x");
        // Out of one: left out with a warning.
        write(server.join("w/x"), "x");
        write(server.join("w/hard"), "h");
        std::fs::hard_link(server.join("w/hard"), server.join("w/hard2")).unwrap();
        symlink("/etc/passwd", server.join("w/passwd")).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(server.join("w/pipe"))
            .status()
            .unwrap();
        assert!(made.success());
        let v = cp(&t, "b1:w", "{}/w");
        assert_eq!(v["files"], 3);
        assert_eq!(read(t.path("w/hard")), b"h");
        assert_eq!(read(t.path("w/hard2")), b"h");
        assert!(!t.path("w/passwd").is_symlink() && !t.path("w/pipe").exists());
        let mut warned: Vec<&str> = v["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        warned.sort_unstable();
        assert_eq!(
            warned,
            [
                r#"Left out "passwd" (a symlink)"#,
                r#"Left out "pipe" (a named pipe)"#
            ]
        );
        let w = t.path("w2").display().to_string();
        let (_, _, err) = t.run(&["cp", "b1:w", &w]);
        assert!(
            err.contains("Left out") && err.contains("Copied 3 files"),
            "{err}"
        );
        // By itself.
        assert!(cp_fails(&t, "b1:w/pipe", "{}/p").contains("neither a file nor a folder"));
        assert!(cp_fails(&t, "{}/dir/x", "b1:w/pipe").contains("neither a file nor a folder"));
        assert!(cp_fails(&t, "/dev/null", "b1:x").contains("neither a file nor a folder"));

        // Here, nothing goes through a symlink below DEST; DEST itself may be one.
        write(t.path("real/keep"), "mine");
        symlink(t.path("real"), t.path("to")).unwrap();
        cp(&t, "b1:followed", "{}/to");
        assert_eq!(read(t.path("real/followed")), b"x");
        std::fs::create_dir(t.path("in")).unwrap();
        symlink(t.path("real"), t.path("in/w")).unwrap();
        assert!(cp_fails(&t, "b1:w", "{}/in").contains("is a symlink"));
        symlink(t.path("real/keep"), t.path("keep")).unwrap();
        cp(&t, "b1:followed", "{}/keep");
        assert!(t.path("keep").is_symlink());
        assert_eq!(read(t.path("real/keep")), b"x");
    }

    /// The answer to the shell call after `n` that pass.
    fn after(t: &TestEnv, n: usize, reply: Reply) {
        for _ in 0..n {
            t.engine.script_once(EXEC, Reply::pass());
        }
        t.engine.script_once(EXEC, reply);
    }

    fn shell(status: i32, stdout: &str, stderr: &str) -> Reply {
        Reply::json(
            200,
            &json!({"status": status, "stdout": stdout, "stderr": stderr}),
        )
    }

    #[test]
    fn files_that_change_meanwhile_are_a_warning() {
        let t = with_box();
        let server = t.engine.server_dir("i-1");
        write(server.join("world/level.dat"), "level");
        // `tar` packed it all, and says that a file changed: the archive is there.
        let real = "PATH=/usr/bin:/bin tar";
        program(
            &t,
            "tar",
            &format!("{real} \"$@\" || exit 2\necho changed >&2\nexit 1"),
        );
        let v = cp(&t, "b1:world", "{}/out");
        assert_eq!(v["files"], 1);
        assert!(
            v["warnings"][0].as_str().unwrap().contains("save-all flush"),
            "{v}"
        );
        assert_eq!(read(t.path("out/level.dat")), b"level");
        // Worse is an error, with what it said.
        program(&t, "tar", "echo tar: broken >&2\nexit 2");
        let err = cp_fails(&t, "b1:world", "{}/out2");
        assert!(err.contains("The box couldn't pack b1:world"), "{err}");
        assert!(err.contains("tar: broken"), "{err}");
        assert!(!t.path("out2").exists());
    }

    #[test]
    fn what_does_not_fit_is_refused_first() {
        let t = with_box();
        write(t.path("x"), noise(20_000));
        let df = |tmp: u64, server: u64| {
            shell(
                0,
                &format!("tmpfs 9 9 {tmp} 1% /tmp\noverlay 9 9 {server} 1% /srv/server\n"),
                "",
            )
        };
        after(&t, 1, df(10, 1000));
        let err = cp_fails(&t, "{}/x", "b1:x");
        assert!(err.contains("the box has 10.0 KiB left in its /tmp"), "{err}");
        assert!(err.contains("tmp_mib"), "{err}");
        after(&t, 1, df(1000, 20));
        let err = cp_fails(&t, "{}/x", "b1:x");
        assert!(
            err.contains("the box has 20.0 KiB left for what its server writes"),
            "{err}"
        );
        assert!(!t.engine.server_dir("i-1").join("x").exists());
        // Where `df` says nothing of use, it is tried.
        program(&t, "df", "echo odd");
        cp(&t, "{}/x", "b1:x");
        assert_eq!(read(t.engine.server_dir("i-1").join("x")), noise(20_000));
    }

    #[test]
    fn an_answer_cut_short_writes_nothing() {
        let t = with_box();
        write(t.engine.server_dir("i-1").join("x"), "content");
        let x = t.path("x").display().to_string();
        for bad in ["", "AAAA", "not base64!"] {
            // The kind, the folder, the archive; then its content.
            after(&t, 3, shell(0, bad, ""));
            let (code, _, err) = t.run(&["cp", "b1:x", &x]);
            assert_eq!(code, 1, "{err}");
            assert!(err.contains("isn't what was asked for"), "{err}");
            clean(&t);
            assert!(!t.path("x").exists());
        }
        for len in ["99999999999999\n", "", "odd\n"] {
            after(&t, 2, shell(0, len, ""));
            if len.len() < 9 {
                // Tried again elsewhere, which is no better.
                after(&t, 2, shell(0, len, ""));
            }
            assert_eq!(t.run(&["cp", "b1:x", &x]).0, 1, "{len:?}");
            clean(&t);
        }
    }

    #[test]
    fn a_stop_ends_what_still_runs_in_the_box() {
        use std::sync::atomic::Ordering;
        let t = with_box();
        write(t.path("dir/x"), "x");
        write(t.path("file"), "x");
        write(t.engine.server_dir("i-1").join("dir/x"), "x");
        let at = |rel: &str| t.path(rel).display().to_string();
        // Works on, whoever left.
        let going = format!("echo $$ > '{0}.new' && mv '{0}.new' '{0}'\nsleep 60", at("going"));
        for (busy, src, dest) in [
            ("tar", at("dir"), "b1:new".to_owned()),
            ("chmod", at("file"), "b1:new".to_owned()),
            ("tar", "b1:dir".to_owned(), at("out")),
            ("gzip", "b1:dir/x".to_owned(), at("out")),
        ] {
            program(&t, busy, &format!("[ \"$1\" = --help ] && exit\n{going}"));
            let ctx = t.ctx();
            let (signal, file) = (ctx.signal, t.path("going"));
            let stop = std::thread::spawn(move || {
                while !file.exists() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                signal.store(2, Ordering::SeqCst);
                let pid = std::fs::read_to_string(&file).unwrap();
                std::fs::remove_file(&file).unwrap();
                pid.trim().parse::<i32>().unwrap()
            });
            let (code, _, err) = t.run_with(&ctx, &["cp", &src, &dest]);
            let pid = stop.join().unwrap();
            assert_eq!(code, 130, "{err}");
            // It goes once its parent, the script's shell, is collected.
            let gone = || unsafe { libc::kill(pid, 0) } != 0;
            for _ in 0..1000 {
                if gone() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(gone(), "{busy} {src} still runs");
            clean(&t);
            std::fs::remove_file(t.path("bin").join(busy)).unwrap();
        }
        assert!(!t.engine.server_dir("i-1").join("new").is_file() && !t.path("out").exists());
    }

    #[test]
    fn a_stop_cleans_up_in_the_box() {
        use std::sync::atomic::Ordering;
        let t = with_box();
        write(t.path("x"), noise(1000));
        write(t.engine.server_dir("i-1").join("x"), noise(1000));
        let x = t.path("x").display().to_string();
        let out = t.path("out").display().to_string();
        for args in [["cp", x.as_str(), "b1:new"], ["cp", "b1:x", out.as_str()]] {
            let ctx = t.ctx();
            // The third call (the first piece in, or packing) hangs; the stop comes then.
            after(&t, 2, shell(0, "", "").after(Duration::from_millis(1500)));
            let signal = ctx.signal;
            let engine = t.engine.clone();
            let had = engine.seen_of(EXEC).len();
            let stop = std::thread::spawn(move || {
                while engine.seen_of(EXEC).len() < had + 3 {
                    std::thread::sleep(Duration::from_millis(5));
                }
                signal.store(2, Ordering::SeqCst);
            });
            let (code, _, err) = t.run_with(&ctx, &args);
            stop.join().unwrap();
            assert_eq!(code, 130, "{err}");
            assert!(err.contains("Cancelled"), "{err}");
            clean(&t);
            let last = t.engine.seen_of(EXEC).pop().unwrap();
            assert_eq!(last.body["argv"][2], CLEAN);
        }
        assert!(!t.engine.server_dir("i-1").join("new").exists() && !t.path("out").exists());
        // Packing ends at one too.
        let ctx = t.ctx();
        let mut w = UntilStopped {
            ctx: &ctx,
            inner: Vec::new(),
        };
        assert!(w.write(b"x").is_ok());
        ctx.signal.store(2, Ordering::SeqCst);
        assert!(w.write(b"x").is_err());
    }
}
