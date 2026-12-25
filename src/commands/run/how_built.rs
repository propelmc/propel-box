//! How the plugins got into a new snapshot, in people's words: the runtime's `layering` (its
//! `docs/recipe.md`, "Layered builds").
//!
//! Where only some plugins changed, the runtime loads those into a snapshot of the rest, and else it starts
//! the server with all of them. The first two builds are always of the second kind. So the first says
//! nothing, and the second, the first with a change, that later ones are faster. After that a line says
//! why it was so again, unless nothing can be done about it (another server than Paper or Purpur, gVisor, a
//! saved one) or it was asked for (`--no-layers`, `--bake`).
//!
//! **The words** are those of the module contract: a "base" and a "layer" are the runtime's own, so a
//! `detail` with a base in it is said in other words here, and itself only with `-v`. Any other one is the
//! line, also for a reason that isn't known here.

use serde_json::Value;

/// What the runtime's progress says as it builds, and its answer again. Told once, by [`line`] and [`differs`].
pub const TOLD_LATER: [&str; 2] = ["whole build: ", "late plugins: "];

fn text<'l>(layering: &'l Value, key: &str) -> &'l str {
    layering[key].as_str().unwrap_or_default()
}

fn list(layering: &Value, key: &str) -> Vec<String> {
    let all = layering[key].as_array().into_iter().flatten();
    all.filter_map(|v| Some(v.as_str()?.to_owned())).collect()
}

/// How it was built, if that is worth a line. `expected`: reasons that this run has for a whole build anyway.
pub fn line(layering: &Value, expected: &[&str]) -> Option<String> {
    if layering["used"] == true {
        let late = list(layering, "late");
        return Some(if late.is_empty() {
            "Built from a snapshot that had all of its plugins".to_owned()
        } else {
            format!(
                "Only {} was loaded anew, into a snapshot of the rest",
                late.join(", ")
            )
        });
    }
    let detail = text(layering, "detail");
    let why = match text(layering, "reason") {
        "" | "first_build" | "server_type" | "backend" | "disabled" => return None,
        reason if expected.contains(&reason) => return None,
        // Only the sentence says whose change. With any other one, nothing is made. When it is done is not
        // said: the runtime waits until no build has run for two seconds.
        "no_base" => {
            let names = detail
                .strip_prefix("there is no base without ")?
                .strip_suffix(" yet")?;
            return Some(format!(
                "Built as a whole. In the background, Propel now prepares for changes of {names}, which then build faster"
            ));
        }
        "base_not_made" => "Propel couldn't make a snapshot without the plugins that changed",
        "no_room" => {
            "there is too little memory or disk space for a snapshot without the plugins that changed"
        }
        "base_failed" => "the snapshot without the plugins that changed couldn't be used",
        "snapshot_failed" => "no snapshot could be made of a server that got plugins while it ran",
        reason => detail.lines().next().unwrap_or(reason),
    };
    Some(format!("Built as a whole: {why}"))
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn whole(reason: &str, detail: &str) -> Option<String> {
        line(&json!({"used": false, "reason": reason, "detail": detail}), &[])
    }

    #[test]
    fn only_what_changed() {
        let one = json!({"used": true, "base": "snp_1", "late": ["Shop", "ShopAddon"]});
        assert_eq!(
            line(&one, &[]).unwrap(),
            "Only Shop, ShopAddon was loaded anew, into a snapshot of the rest"
        );
        let none = line(&json!({"used": true, "base": "snp_1"}), &[]).unwrap();
        assert_eq!(none, "Built from a snapshot that had all of its plugins");
    }

    #[test]
    fn a_whole_build_says_why_where_that_helps() {
        assert_eq!(
            whole("no_base", "there is no base without Shop, ShopAddon yet").unwrap(),
            "Built as a whole. In the background, Propel now prepares for changes of Shop, ShopAddon, which then \
             build faster"
        );
        // Nothing to do about it, or asked for. Nor is anything faster after a build in which nothing changed.
        for quiet in ["first_build", "server_type", "backend", "disabled"] {
            assert_eq!(whole(quiet, "some sentence"), None, "{quiet}");
        }
        assert_eq!(
            whole("no_base", "no base has the plugins that this server has now"),
            None
        );
        assert_eq!(line(&json!({"used": false}), &[]), None);
        // The runtime's sentence, also of a reason that a newer one has.
        for known in ["needs_start", "something_new"] {
            assert_eq!(
                whole(known, "Perms: it has load: STARTUP\nand more").unwrap(),
                "Built as a whole: Perms: it has load: STARTUP"
            );
        }
        let bare = json!({"used": false, "reason": "something_new"});
        assert_eq!(line(&bare, &[]).unwrap(), "Built as a whole: something_new");
        // But none with a word of its own.
        for inside in ["base_not_made", "no_room", "base_failed", "snapshot_failed"] {
            let said = whole(inside, "base snp_1 can't be used").unwrap();
            assert!(
                said.starts_with("Built as a whole: ") && !said.contains("base"),
                "{said}"
            );
        }
        let bakes = json!({"used": false, "reason": "needs_bake", "detail": "snapshot.bake asks for it"});
        assert!(line(&bakes, &[]).is_some());
        assert_eq!(line(&bakes, &["needs_bake"]), None);
    }

    #[test]
    fn what_may_differ() {
        let l = json!({"used": true, "late": ["Shop"], "problems": ["one", "two", "three"]});
        assert_eq!(differs(&l, false), ["one (and 2 more: -v)"]);
        assert_eq!(differs(&l, true), ["one", "two", "three"]);
        assert!(differs(&json!({"used": true}), false).is_empty());
    }
}
