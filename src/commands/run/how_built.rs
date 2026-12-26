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
//! **The words** are those of the module contract: a "base" and a "layer" are the runtime's own, so a
//! `detail` with a base in it begins in other words here, and has its own only with `-v`. What it says after
//! that, such as to give the server more memory, stays. Any other one is the line, also for a reason that
//! isn't known here. An option of the runtime's own command is said as the one here that does the same.
//!
//! **Without a player's visit** ([`unjoined`]): a player logs in to each server before its snapshot, so that the
//! first one after it doesn't wait. Where none can, the runtime builds without that. This is a warning, as a
//! plugin or a setting may be broken, and one for a snapshot that was there too, as each server from it has the
//! problem. The runtime's sentence has it all, so it is said as it is but for its own words. If it has other
//! ones some day, they are said.

use serde_json::Value;

/// Whether the runtime says `msg` as it builds, and its answer again: told once, by [`line`], [`differs`] and
/// [`unjoined`].
pub fn is_told_later(msg: &str) -> bool {
    msg.starts_with(WHOLE) || msg.starts_with("late plugins: ") || msg.contains("`warmup_join = false`")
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
        "base_not_made" | "no_room" => "there is no snapshot without the plugins that changed",
        "base_failed" => "the snapshot without the plugins that changed couldn't be used",
        "snapshot_failed" => "no snapshot could be made of a server that got plugins while it ran",
        reason if detail.is_empty() => reason,
        _ => return Some(format!("Built as a whole: {detail}")),
    };
    // The base comes before the first colon.
    let more = detail.split_once(": ").map(|(_, more)| format!(": {more}"));
    Some(format!("Built as a whole: {why}{}", more.unwrap_or_default()))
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

/// The runtime's `text`, but with the option that does the same here: a `--no-cache` build is a forced one.
fn with_own_option(text: &str) -> String {
    text.replace("`build --force`", "--no-cache")
}

/// That no player could join the server before its snapshot, though one was to: why, what that costs and what to
/// do if it is meant.
pub fn unjoined(warmup_join: &Value) -> Option<String> {
    let said = warmup_join["problem"].as_str()?;
    // A server may give any text as its reason.
    let said: String = said.chars().filter(|c| !c.is_control()).collect();
    let said = with_own_option(&said)
        .replacen("the warmup join failed", "Propel couldn't log a player in", 1)
        .replacen(
            "there was no warmup join, as it failed in the last whole build",
            "Propel logged no player in, as that failed the last time it built the server as a whole",
            1,
        );
    // The last one: the reason comes before it.
    let Some((most, rest)) = said.rsplit_once("under [snapshot]") else {
        return Some(said);
    };
    Some(format!("{most}under [snapshot] in the recipe{rest}"))
}

/// What may be otherwise than after a start with all plugins. All of it with `verbose`, else the first.
pub fn differs(layering: &Value, verbose: bool) -> Vec<String> {
    let mut all = list(layering, "problems");
    // Of a plugin whose work wasn't waited for.
    all.iter_mut().for_each(|p| *p = with_own_option(p));
    if !verbose && all.len() > 1 {
        let more = all.len() - 1;
        all.truncate(1);
        all[0].push_str(&format!(" (and {more} more: -v)"));
    }
    all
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
        for known in ["needs_start", "something_new"] {
            assert_eq!(
                whole(known, "Perms: it has load: STARTUP\nand more").unwrap(),
                "Built as a whole: Perms: it has load: STARTUP"
            );
        }
        let bare = json!({"used": false, "reason": "something_new"});
        assert_eq!(line(&bare, None).unwrap(), "Built as a whole: something_new");
        // Not with a word of its own, but with what helps. These are the runtime's own sentences.
        for (reason, detail, said) in [
            (
                "base_not_made",
                "there is no base without Shop: the server ran out of memory: it has 1024 MiB; set a larger memory_mib",
                "there is no snapshot without the plugins that changed: the server ran out of memory: it has 1024 \
                 MiB; set a larger memory_mib",
            ),
            (
                "no_room",
                "there is no base without Shop yet, and no room for one: the disk is nearly full",
                "there is no snapshot without the plugins that changed: the disk is nearly full",
            ),
            (
                "no_room",
                "base snp_1 can't be used: it was removed meanwhile",
                "there is no snapshot without the plugins that changed: it was removed meanwhile",
            ),
            (
                "base_failed",
                "base snp_1 can't be used: Bank doesn't run in it any more",
                "the snapshot without the plugins that changed couldn't be used: Bank doesn't run in it any more",
            ),
            (
                "snapshot_failed",
                "no snapshot could be made of base snp_1: its garbage collection took longer than 10 s",
                "no snapshot could be made of a server that got plugins while it ran: its garbage collection took \
                 longer than 10 s",
            ),
            (
                "base_failed",
                "",
                "the snapshot without the plugins that changed couldn't be used",
            ),
        ] {
            assert_eq!(
                whole(reason, detail).unwrap(),
                format!("Built as a whole: {said}")
            );
        }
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
        let old = json!({"used": false, "reason": "no_base", "detail": "there is no base without Shop yet"});
        assert_eq!((line(&old, None), next(&old)), (None, None));
        assert_eq!(next(&json!({"used": true, "next_late": []})), None);
    }

    #[test]
    fn a_server_that_no_player_could_join() {
        let said = |problem: &str| unjoined(&json!({"problem": problem})).unwrap();
        // The runtime's own sentences.
        assert_eq!(
            said(
                "the warmup join failed, so the first player on each server started from this snapshot waits some \
                 seconds longer: disconnected during login: \u{1b}[31mMembers only. If that is fine, set \
                 `warmup_join = false` under [snapshot]"
            ),
            "Propel couldn't log a player in, so the first player on each server started from this snapshot waits \
             some seconds longer: disconnected during login: [31mMembers only. If that is fine, set `warmup_join = \
             false` under [snapshot] in the recipe"
        );
        assert_eq!(
            said(
                "there was no warmup join, as it failed in the last whole build (`build --force` tries it again), so \
                 the first player on each server started from this snapshot waits some seconds longer: no. If that \
                 is fine, set `warmup_join = false` under [snapshot]"
            ),
            "Propel logged no player in, as that failed the last time it built the server as a whole (--no-cache \
             tries it again), so the first player on each server started from this snapshot waits some seconds \
             longer: no. If that is fine, set `warmup_join = false` under [snapshot] in the recipe"
        );
        // One of a newer runtime.
        assert_eq!(said("Nobody could join: no"), "Nobody could join: no");
        for nothing in [json!({"required": true}), json!({}), Value::Null] {
            assert_eq!(unjoined(&nothing), None, "{nothing}");
        }
    }

    #[test]
    fn what_may_differ() {
        let l = json!({"used": true, "late": ["Shop"], "problems": ["one", "two", "three"]});
        assert_eq!(differs(&l, false), ["one (and 2 more: -v)"]);
        assert_eq!(differs(&l, true), ["one", "two", "three"]);
        assert!(differs(&json!({"used": true}), false).is_empty());
        // The runtime's own sentence, but with the option that Propel Box has for it.
        let work = json!({"problems": ["Shop had work running when the snapshot was made. Nobody waited for Shop, \
                                        whose work had no end the last time: `build --force` does"]});
        assert_eq!(
            differs(&work, false),
            [
                "Shop had work running when the snapshot was made. Nobody waited for Shop, whose work had no end the \
              last time: --no-cache does"
            ]
        );
    }
}
