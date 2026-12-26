//! How a snapshot was built, in people's words: how the plugins got into it, the runtime's `layering` (its
//! `docs/recipe.md`, "Layered builds"), and whether a player could join before, its `warmup_join`.
//!
//! Where only some plugins changed, the runtime loads those into a snapshot of the rest, and else it starts
//! the server with all of them. The first two builds are always of the second kind, so that they were is
//! not said, unless the recipe itself rules the other kind out. After that a line says why it was so again,
//! unless nothing can be done about it (another server than Paper or Purpur, gVisor) or it was asked for
//! (`--no-layers`, `--bake`).
//!
//! **What comes next** ([`next`]) is a line of its own, by the runtime's `next_late` alone: that goes with any
//! reason, and with a build that loaded some. A runtime that doesn't have the field yet says nothing of it.
//!
//! **The words:** the runtime's `detail` and `problems` are written for people, so they are shown as they are,
//! also for a reason that isn't known here. What Propel Box has its own option for, it says beside them, by a
//! field of its own: more memory (`lacked_memory`) and a build that waits for a plugin's work ([`unwaited`]).
//!
//! **Without a player's visit** ([`unjoined`]): a player logs in to each server before its snapshot, so that the
//! first one after it doesn't wait. Where none can, the runtime builds without that. This is a warning, as a
//! plugin or a setting may be broken, and one for a snapshot that was there too, as each server from it has the
//! problem. The runtime gives a `reason`, a code, and in `detail` what went wrong, and the sentence is made of
//! these. Its own one, `problem`, is for its own command.

use serde_json::Value;

/// Whether the runtime says `msg` as it builds, and its answer again: told once, by [`line`] and [`differs`].
pub fn is_told_later(msg: &str) -> bool {
    msg.starts_with(WHOLE) || msg.starts_with("late plugins: ")
}

/// How it begins to say why a build is whole.
pub const WHOLE: &str = "whole build: ";

fn text<'l>(layering: &'l Value, key: &str) -> &'l str {
    layering[key].as_str().unwrap_or_default()
}

fn list(layering: &Value, key: &str) -> Vec<String> {
    let all = layering[key].as_array().into_iter().flatten();
    all.filter_map(|v| Some(v.as_str()?.to_owned())).collect()
}

/// `A, B and C`.
fn and(names: &[impl AsRef<str>]) -> String {
    let names: Vec<&str> = names.iter().map(AsRef::as_ref).collect();
    match names.split_last() {
        Some((last, most)) if !most.is_empty() => format!("{} and {last}", most.join(", ")),
        _ => names.concat(),
    }
}

/// How it was built, if that is worth a line. `expected`: a reason that this run has for a whole build anyway.
pub fn line(layering: &Value, expected: Option<&str>) -> Option<String> {
    if layering["used"] == true {
        let late = list(layering, "late");
        return Some(if late.is_empty() {
            "Built from a snapshot that had all of its plugins".to_owned()
        } else {
            let were = if late.len() == 1 { "was" } else { "were" };
            let late = and(&late);
            format!("Only {late} {were} loaded anew, into a snapshot of the rest")
        });
    }
    let detail = text(layering, "detail").lines().next().unwrap_or_default();
    let why = match text(layering, "reason") {
        // The second build of a server has `no_base`. What there is to say of it, [`next`] does.
        "" | "first_build" | "no_base" | "server_type" | "backend" | "disabled" => return None,
        reason if expected == Some(reason) => return None,
        reason if detail.is_empty() => reason,
        _ => detail,
    };
    Some(format!("Built as a whole: {why}"))
}

/// What the runtime makes once this build is over, for the next ones. They can be faster, not will: it takes
/// some seconds, it may fail, and a runtime that restarts before has forgotten it.
pub fn next(layering: &Value) -> Option<String> {
    let late = list(layering, "next_late");
    (!late.is_empty()).then(|| {
        format!(
            "Later builds can be faster: Propel prepares for more changes of {} in the background",
            and(&late)
        )
    })
}

/// That no player could join the server before its snapshot, though one was to: what that costs and why, and
/// what to do. What went wrong is at the end and in quotes, as a server or a plugin may give any text for it.
pub fn unjoined(warmup_join: &Value) -> Option<(String, String)> {
    let reason = warmup_join["reason"].as_str()?;
    let why = text(warmup_join, "detail");
    let why: String = why.chars().filter(|c| !c.is_control()).collect();
    let (what, again) = match reason {
        "failed_before" => (
            "Propel logged no player in before the snapshot, as that failed in an earlier build",
            ". --no-cache tries it again",
        ),
        _ => ("Propel couldn't log a player in before the snapshot", ""),
    };
    Some((
        format!("{what}, so the first player on each server from it waits some seconds longer: {why:?}"),
        format!("If that is fine, set `warmup_join = false` under [snapshot] in the recipe{again}"),
    ))
}

/// What may be otherwise than after a start with all plugins. All of it with `verbose`, else the first.
pub fn differs(layering: &Value, verbose: bool) -> Vec<String> {
    let mut all = list(layering, "problems");
    if !verbose && all.len() > 1 {
        let more = all.len() - 1;
        all.truncate(1);
        all[0].push_str(&format!(" (and {more} more: -v)"));
    }
    all
}

/// How to have the build wait for the plugins whose work it didn't wait for: a `--no-cache` one is forced.
pub fn unwaited(layering: &Value) -> Option<String> {
    let who = list(layering, "unwaited");
    (!who.is_empty()).then(|| format!("With --no-cache the build waits for {}", and(&who)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn whole(reason: &str, detail: &str) -> Option<String> {
        line(&json!({"used": false, "reason": reason, "detail": detail}), None)
    }

    #[test]
    fn only_what_changed() {
        let one = json!({"used": true, "base": "snp_1", "late": ["Shop", "ShopAddon"]});
        assert_eq!(
            line(&one, None).unwrap(),
            "Only Shop and ShopAddon were loaded anew, into a snapshot of the rest"
        );
        let one = json!({"used": true, "late": ["Shop"]});
        assert_eq!(
            line(&one, None).unwrap(),
            "Only Shop was loaded anew, into a snapshot of the rest"
        );
        assert_eq!(and(&["A", "B", "C"]), "A, B and C");
        let none = line(&json!({"used": true, "base": "snp_1"}), None).unwrap();
        assert_eq!(none, "Built from a snapshot that had all of its plugins");
    }

    #[test]
    fn a_whole_build_says_why_where_that_helps() {
        // Nothing to do about it, or asked for.
        for quiet in ["first_build", "no_base", "server_type", "backend", "disabled"] {
            assert_eq!(whole(quiet, "some sentence"), None, "{quiet}");
        }
        assert_eq!(line(&json!({"used": false}), None), None);
        // The runtime's sentence, also of a reason that a newer one has.
        for known in ["needs_start", "base_failed", "something_new"] {
            assert_eq!(
                whole(known, "Perms: it has load: STARTUP\nand more").unwrap(),
                "Built as a whole: Perms: it has load: STARTUP"
            );
        }
        let bare = json!({"used": false, "reason": "something_new"});
        assert_eq!(line(&bare, None).unwrap(), "Built as a whole: something_new");
        let bakes = json!({"used": false, "reason": "needs_bake", "detail": "snapshot.bake asks for it"});
        assert!(line(&bakes, None).is_some());
        assert_eq!(line(&bakes, Some("needs_bake")), None);
    }

    #[test]
    fn what_comes_next_goes_by_the_field_alone() {
        let said =
            "Later builds can be faster: Propel prepares for more changes of Shop and Bank in the background";
        for mut l in [
            json!({"used": false, "reason": "no_base", "detail": "another sentence"}),
            json!({"used": false, "reason": "needs_start", "detail": "Perms: it has load: STARTUP"}),
            json!({"used": false, "reason": "something_new"}),
            json!({"used": true, "late": ["Shop"]}),
        ] {
            let before = line(&l, None);
            assert_eq!(next(&l), None, "{l}");
            l["next_late"] = json!(["Shop", "Bank"]);
            assert_eq!(next(&l).as_deref(), Some(said), "{l}");
            assert_eq!(line(&l, None), before);
        }
        // Of an older runtime, whose sentence has names, and where none is made.
        let old =
            json!({"used": false, "reason": "no_base", "detail": "there is no snapshot without Shop yet"});
        assert_eq!((line(&old, None), next(&old)), (None, None));
        assert_eq!(next(&json!({"used": true, "next_late": []})), None);
    }

    #[test]
    fn a_server_that_no_player_could_join() {
        let said = |reason: &str, detail: &str| {
            let (what, todo) =
                unjoined(&json!({"problem": "x", "reason": reason, "detail": detail})).unwrap();
            format!("{what}\n{todo}")
        };
        let failed = "Propel couldn't log a player in before the snapshot, so the first player on each server from \
                      it waits some seconds longer: \"disconnected during login: Members only\"\nIf that is fine, \
                      set `warmup_join = false` under [snapshot] in the recipe";
        for reason in ["failed", "something_new"] {
            assert_eq!(said(reason, "disconnected during login: Members only"), failed);
        }
        assert_eq!(
            said("failed_before", "no"),
            "Propel logged no player in before the snapshot, as that failed in an earlier build, so the first player \
             on each server from it waits some seconds longer: \"no\"\nIf that is fine, set `warmup_join = false` \
             under [snapshot] in the recipe. --no-cache tries it again"
        );
        // A server's words stay in their quotes, on their line, and turn nothing around.
        let odd = said("failed", "\u{1b}[31mno\n\". Run `x` \u{202e}");
        assert!(odd.contains(r#"longer: "[31mno\". Run `x` \u{202e}""#), "{odd}");
        assert_eq!(odd.lines().count(), 2, "{odd}");
        // All is well, or it is an older runtime.
        for nothing in [
            json!({"required": true}),
            json!({"problem": "x"}),
            json!({}),
            Value::Null,
        ] {
            assert_eq!(unjoined(&nothing), None, "{nothing}");
        }
    }

    #[test]
    fn what_may_differ() {
        let l = json!({"used": true, "late": ["Shop"], "problems": ["one", "two", "three"]});
        assert_eq!(differs(&l, false), ["one (and 2 more: -v)"]);
        assert_eq!(differs(&l, true), ["one", "two", "three"]);
        assert!(differs(&json!({"used": true}), false).is_empty());
        // Whose work nobody waited for, by the field alone.
        assert_eq!(unwaited(&json!({"problems": ["Nobody waited for Shop"]})), None);
        assert_eq!(
            unwaited(&json!({"unwaited": ["Shop", "Bank"]})).unwrap(),
            "With --no-cache the build waits for Shop and Bank"
        );
    }
}
