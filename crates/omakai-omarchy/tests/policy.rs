//! The omarchy risk policy against the real `omarchy commands --json` of Omarchy 4.5.

use omakai_core::Risk;
use omakai_omarchy::Catalog;

fn catalog() -> Catalog {
    Catalog::from_json(include_str!("fixtures/commands.json")).expect("fixture parses")
}

fn tier(catalog: &Catalog, route: &str) -> Risk {
    let words: Vec<String> = route.split_whitespace().map(str::to_string).collect();
    let (entry, used) = catalog.resolve(&words).unwrap_or_else(|| panic!("no route for {route}"));
    assert_eq!(used, words.len(), "{route} resolved to the shorter route {}", entry.route);
    entry.risk().risk
}

#[test]
fn fixture_has_all_429_commands() {
    assert_eq!(catalog().len(), 429);
}

#[test]
fn nothing_that_needs_sudo_is_below_deny() {
    let catalog = catalog();
    let sudo: Vec<_> = catalog.entries().iter().filter(|e| e.requires_sudo).collect();
    assert_eq!(sudo.len(), 100);
    for entry in sudo {
        assert_eq!(entry.risk().risk, Risk::Deny, "{}", entry.route);
        assert!(entry.risk().reason.contains("sudo"), "{}", entry.route);
    }
}

#[test]
fn named_routes_have_the_expected_tier() {
    use Risk::{Ask, Deny, ReadOnly};
    let table: &[(&str, Risk)] = &[
        // Queries.
        ("theme current", ReadOnly),
        ("theme list", ReadOnly),
        ("theme bg current", ReadOnly),
        ("font current", ReadOnly),
        ("font list", ReadOnly),
        ("version", ReadOnly),
        ("version channel", ReadOnly),
        ("battery status", ReadOnly),
        ("network status", ReadOnly),
        ("weather status", ReadOnly),
        ("plugin list", ReadOnly),
        ("powerprofiles list", ReadOnly),
        ("channel current", ReadOnly),
        ("drive info", ReadOnly),
        ("hibernation available", ReadOnly),
        ("update available", ReadOnly),
        ("pkg present", ReadOnly),
        ("pkg missing", ReadOnly),
        ("cmd present", ReadOnly),
        ("toggle enabled", ReadOnly),
        ("system stats", ReadOnly),
        ("hw laptop", ReadOnly),
        ("hw nvidia", ReadOnly),
        ("hw match", ReadOnly),
        ("hyprland workspace layout current", ReadOnly),
        // Changes a person should see first.
        ("theme set", Ask),
        ("theme install", Ask),
        ("theme remove", Ask),
        ("theme bg next", Ask),
        ("font set", Ask),
        ("toggle nightlight", Ask),
        ("toggle idle", Ask),
        ("audio output volume", Ask),
        ("brightness display", Ask),
        ("bluetooth power", Ask),
        ("capture screenshot", Ask),
        ("screenshot", Ask),
        ("launch browser", Ask),
        ("launch terminal", Ask),
        ("launch tui", Ask),
        ("notification send", Ask),
        ("restart shell", Ask),
        ("restart audio", Ask),
        ("default browser", Ask),
        ("plugin add", Ask),
        ("plugin remove", Ask),
        ("webapp install", Ask),
        ("webapp remove", Ask),
        ("install browser", Ask),
        ("hyprland monitor scaling", Ask),
        ("hw recover internal monitor", Ask),
        ("dns", Ask),
        ("hook", Ask),
        ("shell", Ask),
        ("tailscale send", Ask),
        ("setup git", Ask),
        ("theme refresh", Ask),
        ("theme update", Ask),
        ("weather location", Ask),
        // Never.
        ("update", Deny),
        ("up", Deny),
        ("update system pkgs", Deny),
        ("update aur pkgs", Deny),
        ("update restart", Deny),
        ("update firmware", Deny),
        ("upgrade to quattro", Deny),
        ("reinstall", Deny),
        ("reinstall configs", Deny),
        ("reinstall pkgs", Deny),
        ("setup factory reset", Deny),
        ("system factory reset", Deny),
        ("remove browser", Deny),
        ("remove preinstalls", Deny),
        ("remove gaming battlenet", Deny),
        ("remove service ssh agent", Deny),
        ("refresh hyprland", Deny),
        ("refresh config", Deny),
        ("refresh shell", Deny),
        ("pkg add", Deny),
        ("pkg drop", Deny),
        ("pkg remove", Deny),
        ("pkg install", Deny),
        ("pkg aur add", Deny),
        ("snapshot", Deny),
        ("system", Deny),
        ("logout", Deny),
        ("reboot", Deny),
        ("shutdown", Deny),
        ("system lock", Deny),
        ("agent account add", Deny),
        ("agent account list", Deny),
        ("agent account copy", Deny),
        ("agent account remove", Deny),
        ("agent prompt", Deny),
        ("dev link", Deny),
        ("dev status", Deny),
        ("migrate", Deny),
        ("migrate notify", Deny),
        ("channel set", Deny),
        ("sudo passwordless", Deny),
        ("setup security sshd", Deny),
        ("setup security ssh agent", Deny),
        ("drive password", Deny),
        ("hibernation setup", Deny),
        ("kernel", Deny),
        ("windows vm", Deny),
        ("webapp remove all", Deny),
        ("tui remove all", Deny),
        ("hyprland window close all", Deny),
        ("network password", Deny),
        ("network qr", Deny),
        ("install dev-env", Deny),
        ("install dev env", Deny),
        ("install service tailscale", Deny),
        ("debug", Deny),
    ];
    assert!(table.len() >= 40);
    let catalog = catalog();
    let wrong: Vec<String> = table
        .iter()
        .filter(|(route, want)| tier(&catalog, route) != *want)
        .map(|(route, want)| format!("{route}: want {want:?}, got {:?}", tier(&catalog, route)))
        .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Everything the model may run without asking, listed in full. A new Omarchy release
/// that adds a route to this set fails here, so a person looks at it.
#[test]
fn the_read_only_set_is_exactly_this() {
    let expected = "\
battery present;battery status;channel current;cmd missing;cmd present;drive info;font current;font list;\
hibernation available;hw aarch64;hw aarch64 apple;hw aarch64 gb10;hw aarch64 n1x;hw aarch64 qualcomm;\
hw asus expertbook b9406;hw asus rog;hw asus zenbook ux5406aa;hw dell xps haptic touchpad;hw dell xps oled;\
hw dell xps13 dx13260 ptl;hw dell xps13 sidecar amps;hw display;hw elgato camlink 4k;hw external monitors;\
hw framework16;hw hybrid gpu;hw intel;hw intel ptl;hw intel sof;hw laptop;hw match;hw match device tree;\
hw nvidia;hw nvidia display;hw nvidia gsp;hw nvidia without gsp;hw platform;hw surface;hw touchpad;\
hw touchscreen;hw vm;hw vulkan;hw webcam;hw x86;hyprland toggle disabled;hyprland toggle enabled;\
hyprland workspace layout current;network status;pkg aur accessible;pkg missing;pkg present;plugin list;\
plymouth current;plymouth list;power present;powerprofiles list;system stats;theme bg current;theme current;\
theme list;toggle enabled;update available;version;version channel;version pkgs;weather status";
    let catalog = catalog();
    let actual: Vec<&str> = catalog
        .entries()
        .iter()
        .filter(|e| e.risk().risk == Risk::ReadOnly)
        .map(|e| e.route.strip_prefix("omarchy ").unwrap())
        .collect();
    assert_eq!(actual.join(";"), expected);
}

#[test]
fn tier_counts_over_the_fixture() {
    let catalog = catalog();
    let count = |risk| catalog.entries().iter().filter(|e| e.risk().risk == risk).count();
    assert_eq!((count(Risk::ReadOnly), count(Risk::Ask), count(Risk::Deny)), (66, 212, 151));
}

#[test]
fn whole_groups_are_denied() {
    let catalog = catalog();
    for entry in catalog.entries() {
        let route = entry.route.strip_prefix("omarchy ").unwrap();
        let first = route.split(' ').next().unwrap();
        let grouped = ["remove", "refresh", "reinstall", "dev", "migrate", "snapshot", "sudo", "upgrade"].contains(&first)
            || (first == "update" && route != "update available")
            || route.starts_with("agent account ")
            || route.starts_with("setup security ");
        if grouped {
            assert_eq!(entry.risk().risk, Risk::Deny, "{route}");
        }
    }
}

#[test]
fn an_alias_cannot_dodge_the_policy() {
    let catalog = catalog();
    // `omarchy reboot` is an alias of `omarchy system`; `plugin rm` of `plugin remove`.
    for (alias, canonical) in [("reboot", "omarchy system"), ("plugin rm", "omarchy plugin remove"), ("background", "omarchy theme bg-switcher")] {
        let words: Vec<String> = alias.split(' ').map(str::to_string).collect();
        let (entry, _) = catalog.resolve(&words).unwrap();
        assert_eq!(entry.route, canonical);
    }
    assert_eq!(tier(&catalog, "reboot"), Risk::Deny);
}

#[test]
fn hidden_commands_are_denied() {
    let json = r#"{"commands":[{"route":"omarchy theme list","binary":"omarchy-theme-list","hidden":true}]}"#;
    let catalog = Catalog::from_json(json).unwrap();
    assert_eq!(catalog.entries()[0].risk().risk, Risk::Deny);
}

#[test]
fn resolution_picks_the_longest_route() {
    let catalog = catalog();
    let resolve = |text: &str| {
        let words: Vec<String> = text.split(' ').map(str::to_string).collect();
        catalog.resolve(&words).map(|(e, n)| (e.binary.clone(), words[n..].join(" ")))
    };
    assert_eq!(resolve("theme set nord"), Some(("omarchy-theme-set".into(), "nord".into())));
    assert_eq!(resolve("theme bg set /tmp/a.png"), Some(("omarchy-theme-bg-set".into(), "/tmp/a.png".into())));
    assert_eq!(resolve("brightness display +10%"), Some(("omarchy-brightness-display".into(), "+10%".into())));
    assert_eq!(resolve("brightness display apple +10%"), Some(("omarchy-brightness-display-apple".into(), "+10%".into())));
    assert_eq!(resolve("system reboot"), Some(("omarchy-system".into(), "reboot".into())));
    assert_eq!(resolve("system lock"), Some(("omarchy-system-lock".into(), String::new())));
    assert_eq!(resolve("install dev env ruby"), Some(("omarchy-install-dev-env".into(), "ruby".into())));
    assert_eq!(resolve("omarchy-theme-set nord"), Some(("omarchy-theme-set".into(), "nord".into())));
    assert_eq!(resolve("theme"), None);
    assert_eq!(resolve("nonsense here"), None);
    assert_eq!(resolve("omarchy-nonsense"), None);
}

#[test]
fn help_finds_commands_and_is_stable() {
    let catalog = catalog();
    let words = |text: &str| text.split(' ').map(str::to_string).collect::<Vec<_>>();
    let theme = catalog.help(&words("theme"));
    // The whole group is visible in one call: the best in full, the rest one line each.
    assert!(theme.starts_with("33 commands match \"theme\":\n\nomarchy theme bg cache"), "{theme}");
    assert!(theme.contains("omarchy theme current  [runs freely]\n  Show current theme"), "{theme}");
    assert!(theme.contains("\nomarchy theme set <theme-name>\n"), "{theme}");
    assert!(theme.contains("\nomarchy theme list\n"), "{theme}");
    assert!(theme.len() < 3000, "{}", theme.len());
    assert_eq!(theme, catalog.help(&words("theme")));

    let shot = catalog.help(&words("screenshot"));
    assert!(shot.contains("omarchy capture screenshot [smart|region|windows|fullscreen|scroll] [copy|save]"), "{shot}");

    let update = catalog.help(&words("update"));
    assert!(update.contains("omarchy update available  [runs freely]"), "{update}");
    assert!(update.contains("omarchy update [-y]"), "{update}");

    let set = catalog.help(&words("theme set"));
    assert!(set.contains("omarchy theme set <theme-name>  [asks the user]\n  Apply an Omarchy theme"), "{set}");

    let two = catalog.help(&words("theme set"));
    assert!(two.lines().nth(2).unwrap().starts_with("omarchy theme set "), "{two}");

    assert!(catalog.help(&words("zzzzqqq")).starts_with("No Omarchy command matches"));
    let groups = catalog.help(&[]);
    assert!(groups.starts_with("429 Omarchy commands in these groups:"), "{groups}");
    assert!(groups.contains("theme (17)"), "{groups}");
}

#[test]
fn closest_routes_for_a_typo() {
    let catalog = catalog();
    let words = |text: &str| text.split(' ').map(str::to_string).collect::<Vec<_>>();
    let routes = |text: &str| catalog.closest(&words(text), 5).iter().map(|e| e.route.clone()).collect::<Vec<_>>();
    assert_eq!(routes("theme sett nord")[0], "omarchy theme set");
    assert!(routes("themes list").contains(&"omarchy theme list".to_string()));
    assert!(routes("theme").iter().all(|r| r.starts_with("omarchy theme")));
    assert!(routes("qqqq").is_empty());
}
