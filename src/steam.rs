//! Finds the Steam install, its libraries and the installed games.

use serde::Serialize;
use std::path::{Path, PathBuf};
use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

pub struct Steam {
    root: PathBuf,
}

#[derive(Serialize)]
pub struct InstalledGame {
    pub app_id: u32,
    pub name: String,
    pub supported: bool,
}

impl Steam {
    pub fn locate() -> Option<Steam> {
        let read = |hive, key: &str, value: &str| -> Option<String> {
            RegKey::predef(hive).open_subkey(key).ok()?.get_value(value).ok()
        };
        read(HKEY_CURRENT_USER, r"Software\Valve\Steam", "SteamPath")
            .or_else(|| read(HKEY_LOCAL_MACHINE, r"SOFTWARE\WOW6432Node\Valve\Steam", "InstallPath"))
            .and_then(|p| Steam::at(p.into()))
    }

    pub fn at(root: PathBuf) -> Option<Steam> {
        root.join("steamapps").is_dir().then_some(Steam { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn games(&self) -> Vec<InstalledGame> {
        let mut libraries = vec![self.root.clone()];
        if let Ok(text) = std::fs::read_to_string(self.root.join("steamapps/libraryfolders.vdf")) {
            libraries.extend(vdf_values(&text, "path").map(PathBuf::from));
        }
        let mut games: Vec<InstalledGame> = libraries
            .iter()
            .filter_map(|l| std::fs::read_dir(l.join("steamapps")).ok())
            .flatten()
            .flatten()
            .filter(|e| {
                let name = e.file_name();
                let name = name.to_string_lossy();
                name.starts_with("appmanifest_") && name.ends_with(".acf")
            })
            .filter_map(|e| {
                let text = std::fs::read_to_string(e.path()).ok()?;
                let app_id = vdf_values(&text, "appid").next()?.parse().ok()?;
                let name = vdf_values(&text, "name").next()?;
                Some(InstalledGame { app_id, name, supported: crate::games::find(app_id).is_some() })
            })
            // Not a game: the shared redistributables every library has.
            .filter(|g| g.app_id != 228980)
            .collect();
        games.sort_by_key(|g| (!g.supported, g.name.to_lowercase()));
        // The main library is normally listed in libraryfolders.vdf too.
        games.dedup_by_key(|g| g.app_id);
        games
    }

    /// Existing `userdata/<account>/<app>/<relative>` files, over all accounts.
    pub fn user_files(&self, app_id: u32, relative: &str) -> Vec<PathBuf> {
        let Ok(users) = std::fs::read_dir(self.root.join("userdata")) else { return Vec::new() };
        let mut files: Vec<PathBuf> = users
            .flatten()
            .map(|u| u.path().join(app_id.to_string()).join(relative))
            .filter(|p| p.is_file())
            .collect();
        files.sort();
        files
    }
}

/// Values of all `"key" "value"` lines in Valve's VDF text format, at any depth.
fn vdf_values<'a>(text: &'a str, key: &'a str) -> impl Iterator<Item = String> + 'a {
    text.lines().filter_map(move |line| {
        let rest = line.trim().strip_prefix('"')?.strip_prefix(key)?.strip_prefix('"')?;
        let value = rest.trim().strip_prefix('"')?.strip_suffix('"')?;
        Some(value.replace("\\\\", "\\").replace("\\\"", "\""))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_vdf_values() {
        let text = "\"a\"\n{\n\t\"path\"\t\t\"D:\\\\Steam Library\"\n\t\"paths\"\t\"no\"\n\t\"path\" \"E:\\\\x\"\n}";
        assert_eq!(vdf_values(text, "path").collect::<Vec<_>>(), [r"D:\Steam Library", r"E:\x"]);
    }
}
