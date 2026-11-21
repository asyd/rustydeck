//! Finds an application's icon the way desktop shells and mixers do: through
//! its `.desktop` file's `Icon=`, then by icon name in the icon themes,
//! Flatpak exports included.

use std::{
    fs,
    path::{Path, PathBuf},
};

fn data_dirs() -> Vec<PathBuf> {
    let home = dirs::home_dir().unwrap_or_default();
    vec![
        home.join(".local/share"),
        home.join(".local/share/flatpak/exports/share"),
        PathBuf::from("/var/lib/flatpak/exports/share"),
        PathBuf::from("/usr/local/share"),
        PathBuf::from("/usr/share"),
    ]
}

/// Looks up icon names (best first) in the hicolor/breeze themes and pixmaps.
pub fn find_by_names(names: &[String]) -> Option<PathBuf> {
    let home = dirs::home_dir().unwrap_or_default();
    let mut roots: Vec<PathBuf> = data_dirs().into_iter().map(|d| d.join("icons")).collect();
    roots.insert(1, home.join(".icons"));
    let sizes = [
        "scalable", "512x512", "256x256", "192x192", "128x128", "96x96", "64x64", "48x48",
    ];
    for name in names.iter().filter(|n| !n.is_empty()) {
        let as_path = Path::new(name);
        if as_path.is_absolute() {
            if as_path.is_file() {
                return Some(as_path.to_owned());
            }
            continue;
        }
        for root in &roots {
            for theme in ["hicolor", "breeze"] {
                for size in sizes {
                    for ext in ["svg", "png"] {
                        let path = root
                            .join(theme)
                            .join(size)
                            .join("apps")
                            .join(format!("{name}.{ext}"));
                        if path.is_file() {
                            return Some(path);
                        }
                    }
                }
            }
        }
        for ext in ["svg", "png"] {
            let path = Path::new("/usr/share/pixmaps").join(format!("{name}.{ext}"));
            if path.is_file() {
                return Some(path);
            }
        }
    }
    None
}

/// `Icon=` of a desktop file, read from its `[Desktop Entry]` group.
fn desktop_field(text: &str, key: &str) -> Option<String> {
    let mut in_entry = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
        } else if in_entry && let Some(v) = line.strip_prefix(key).and_then(|r| r.strip_prefix('='))
        {
            return Some(v.trim().to_owned());
        }
    }
    None
}

/// Icon of an app known only by a loose name (e.g. "deezer"): the first desktop
/// file whose basename or `Name=` contains it (case-insensitive) and that has an
/// `Icon=` that resolves. Lets an app's icon show before it ever plays.
pub fn find_matching(pattern: &str) -> Option<PathBuf> {
    let pattern = pattern.to_lowercase();
    for dir in data_dirs().into_iter().map(|d| d.join("applications")) {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        files.sort();
        for path in files {
            if path.extension().is_none_or(|e| e != "desktop") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            let name = desktop_field(&text, "Name").unwrap_or_default();
            if !(stem.to_lowercase().contains(&pattern) || name.to_lowercase().contains(&pattern)) {
                continue;
            }
            if let Some(icon) = desktop_field(&text, "Icon")
                && let Some(found) = find_by_names(&[icon])
            {
                return Some(found);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_desktop_entry_group_only() {
        let text = "[Desktop Entry]\nName=Deezer\nIcon=dev.aunetx.deezer\n\n[Desktop Action new]\nName=Other\nIcon=nope\n";
        assert_eq!(
            desktop_field(text, "Icon").as_deref(),
            Some("dev.aunetx.deezer")
        );
        assert_eq!(desktop_field(text, "Name").as_deref(), Some("Deezer"));
        assert_eq!(desktop_field("[Other]\nIcon=x\n", "Icon"), None);
        // `Name[fr]=` must not match `Name`.
        assert_eq!(desktop_field("[Desktop Entry]\nName[fr]=X\n", "Name"), None);
    }
}
