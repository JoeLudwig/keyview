use super::{Binding, Bindings, Game, LoadError};
use crate::steam::Steam;
use serde_json::Value;
use std::path::PathBuf;

pub struct Enshrouded;

const DEFAULTS: &str = include_str!("enshrouded_defaults.txt");

impl Game for Enshrouded {
    fn app_id(&self) -> u32 {
        1203620
    }

    /// Steam Cloud folder, one per Steam account that has played on this machine.
    fn files(&self, steam: &Steam) -> Vec<PathBuf> {
        steam.user_files(self.app_id(), "remote/user_settings.json")
    }

    fn load(&self, steam: &Steam) -> Result<Bindings, LoadError> {
        // With several accounts, the one that changed settings last is the one playing.
        let newest = self
            .files(steam)
            .into_iter()
            .max_by_key(|p| p.metadata().and_then(|m| m.modified()).ok());
        let Some(path) = newest else {
            let mut b = parse(&Value::Null);
            b.notes.push("No Enshrouded settings file found yet; showing the game's defaults.".into());
            return Ok(b);
        };
        let error = |message: &str, e: &dyn std::fmt::Display| LoadError {
            message: message.into(),
            detail: format!("{}: {e}", path.display()),
        };
        let text = std::fs::read_to_string(&path).map_err(|e| error("the settings file can't be read.", &e))?;
        let json = serde_json::from_str(&text).map_err(|e| error("the settings file is damaged.", &e))?;
        Ok(parse(&json))
    }
}

/// Default bindings, paired with the settings array ("gameplay" or "ui") they belong to.
fn defaults() -> Vec<(&'static str, Binding)> {
    let mut out = Vec::new();
    let mut head = ["", "", ""];
    for line in DEFAULTS.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(h) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            let mut parts = h.split('|').map(str::trim);
            head = std::array::from_fn(|_| parts.next().expect("section header has 3 fields"));
            continue;
        }
        let mut parts = line.split('|').map(str::trim);
        let [id, label, first, second, modality]: [&str; 5] =
            std::array::from_fn(|_| parts.next().expect("binding has 5 fields"));
        let combos = [first, second]
            .into_iter()
            .filter(|c| !c.is_empty() && *c != "?")
            .map(|c| c.split('+').map(String::from).collect())
            .collect();
        out.push((
            head[1],
            Binding {
                group: head[0].into(),
                section: head[2].into(),
                id: id.into(),
                label: label.into(),
                combos,
                modality: modality.into(),
                toggle: false,
                customized: false,
                unknown: first == "?",
            },
        ));
    }
    out
}

fn parse(settings: &Value) -> Bindings {
    let kbm = &settings["input"]["keyboardMouse"];
    let mut all = defaults();
    let mut notes = Vec::new();

    for (id, key) in [
        ("Sprint", "isSprintInputToggle"),
        ("Walk", "isSlowWalkInputToggle"),
        ("Sneak", "isSneakInputToggle"),
    ] {
        if let Some((_, b)) = all.iter_mut().find(|(s, b)| *s == "gameplay" && b.id == id) {
            b.toggle = kbm[key].as_bool().unwrap_or(false);
        }
    }

    let preset = kbm["selectedPresetId"].as_str().unwrap_or("PresetA");
    let custom = preset == "Custom";
    if custom {
        for scope in ["gameplay", "ui"] {
            for entry in kbm["bindings"][scope].as_array().into_iter().flatten() {
                apply(&mut all, scope, entry);
            }
        }
    } else if preset != "PresetA" {
        notes.push(format!("Unknown preset \"{preset}\"; showing Preset A."));
    }

    Bindings {
        profile: if custom { "Custom" } else { "Preset A" }.into(),
        notes,
        bindings: all.into_iter().map(|(_, b)| b).collect(),
    }
}

/// Applies one `{ id, action: { primary, secondary, modality, toggle } }` override.
fn apply(all: &mut Vec<(&'static str, Binding)>, scope: &'static str, entry: &Value) {
    let Some(id) = entry["id"].as_str() else { return };
    let action = &entry["action"];
    let combos: Vec<_> = ["primary", "secondary"]
        .iter()
        .filter_map(|slot| combo(&action[slot]))
        .collect();

    let index = all.iter().position(|(s, b)| *s == scope && b.id == id).unwrap_or_else(|| {
        all.push((
            scope,
            Binding {
                group: if scope == "ui" { "Menus" } else { "Gameplay" }.into(),
                section: "Other".into(),
                id: id.into(),
                label: humanize(id),
                combos: Vec::new(),
                modality: "Press".into(),
                toggle: false,
                customized: true,
                unknown: true,
            },
        ));
        all.len() - 1
    });
    let b = &mut all[index].1;
    // The game may write out unchanged entries too, so compare instead of assuming a change.
    b.customized = b.unknown || b.combos != combos;
    b.unknown = false;
    b.combos = combos;
    if let Some(m) = action["modality"].as_str() {
        // The game shows "Contextual" for actions that react to both tap and hold.
        if b.modality != "Contextual" {
            b.modality = m.into();
        }
    }
    if let Some(t) = action["toggle"].as_bool() {
        b.toggle |= t;
    }
}

fn combo(v: &Value) -> Option<Vec<String>> {
    let main = control(&v["operation"])?;
    let mut keys: Vec<String> =
        v["modifiers"].as_array().into_iter().flatten().filter_map(control).collect();
    keys.push(main);
    Some(keys)
}

/// Turns the game's `{ type, id, axis, gesture }` into a single key name.
fn control(op: &Value) -> Option<String> {
    let id = op["id"].as_str().unwrap_or("");
    let axis = op["axis"].as_str().unwrap_or("");
    let direction = match axis {
        "PositiveY" => "Up",
        "NegativeY" => "Down",
        "PositiveX" => "Right",
        "NegativeX" => "Left",
        _ => "",
    };
    match op["type"].as_str()? {
        "Invalid" => None,
        "Key" if id.is_empty() => None,
        "MouseButton" => Some(format!("Mouse{}", id.trim_start_matches("Mouse"))),
        "MouseWheel" => Some(format!("Wheel{direction}")),
        "MouseMove" => Some(format!("MouseMove{direction}")),
        _ => Some(id.into()),
    }
}

/// "BuildingModeFly" -> "Building Mode Fly"
fn humanize(id: &str) -> String {
    let mut out = String::new();
    for c in id.chars() {
        if c.is_uppercase() && !out.is_empty() {
            out.push(' ');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn get<'a>(b: &'a Bindings, id: &str) -> &'a Binding {
        b.bindings.iter().find(|b| b.id == id).unwrap()
    }

    #[test]
    fn errors_only_reveal_the_path_locally() {
        let root = std::env::temp_dir().join(format!("keyview-test-{}", std::process::id()));
        let folder = root.join("userdata/987654/1203620/remote");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::create_dir_all(root.join("steamapps")).unwrap();
        let steam = Steam::at(root.clone()).unwrap();
        let errors = [&b"{ not json"[..], &b"\xff\xfe"[..]].map(|content| {
            std::fs::write(folder.join("user_settings.json"), content).unwrap();
            Enshrouded.load(&steam).unwrap_err()
        });
        std::fs::remove_dir_all(&root).unwrap();
        for e in errors {
            assert!(e.detail.contains("987654"), "{e:?}");
            assert!(!e.message.contains("987654") && !e.message.contains(['/', '\\']), "{e:?}");
        }
    }

    #[test]
    fn defaults_are_unique_per_scope() {
        let all = defaults();
        assert!(all.len() > 120);
        for (i, (s, b)) in all.iter().enumerate() {
            assert!(!all[..i].iter().any(|(s2, b2)| s == s2 && b.id == b2.id), "{}", b.id);
        }
    }

    #[test]
    fn preset_ignores_overrides_but_reads_toggles() {
        let b = parse(&json!({"input": {"keyboardMouse": {
            "selectedPresetId": "PresetA", "isSneakInputToggle": true,
            "bindings": {"gameplay": [{"id": "Jump", "action": {}}], "ui": []}}}}));
        assert_eq!(b.profile, "Preset A");
        assert_eq!(get(&b, "Jump").combos, [["Space"]]);
        assert!(get(&b, "Sneak").toggle);
        assert!(!get(&b, "Sprint").toggle);
    }

    #[test]
    fn custom_overrides_replace_unbind_and_add() {
        let key = |id: &str| json!({"type": "Key", "id": id, "axis": "Invalid", "gesture": "Invalid"});
        let none = json!({"operation": {"type": "Invalid", "id": ""}, "modifiers": []});
        let b = parse(&json!({"input": {"keyboardMouse": {
            "selectedPresetId": "Custom",
            "bindings": {"gameplay": [
                {"id": "Evade", "action": {
                    "primary": {"operation": {"type": "MouseButton", "id": "Button4"}, "modifiers": []},
                    "secondary": {"operation": {"type": "MouseWheel", "axis": "NegativeY"}, "modifiers": [key("LeftAlt")]},
                    "modality": "Tap"}},
                {"id": "Glider", "action": {"primary": none, "secondary": none}},
                {"id": "UiMap", "action": {"primary": {"operation": key("M"), "modifiers": []}, "secondary": none}},
                {"id": "BrandNew", "action": {"primary": {"operation": key("K"), "modifiers": []}}}
            ], "ui": []}}}}));
        let evade = get(&b, "Evade");
        assert_eq!(evade.combos, [vec!["MouseButton4"], vec!["LeftAlt", "WheelDown"]]);
        assert_eq!(evade.modality, "Tap");
        assert!(evade.customized);
        assert!(get(&b, "Glider").combos.is_empty() && get(&b, "Glider").customized);
        assert!(!get(&b, "UiMap").customized);
        assert_eq!(get(&b, "BrandNew").label, "Brand New");
        assert!(!get(&b, "Jump").customized);
    }
}
