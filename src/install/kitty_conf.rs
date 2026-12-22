//! The key mappings in `kitty.conf` and the files it includes, so `install kitty --apply` never
//! takes a key the user already mapped, and old taskvoice mappings on Kitty's own keys are found.
//!
//! Only what matters for that is read: `map` lines (options such as `--when-focus-on` skipped,
//! the first key of a sequence like `ctrl+shift+a>m`), `kitty_mod`, and `include` /
//! `globinclude` (relative to the including file, at most a few levels deep). Keys are compared
//! in a normal form: modifiers named one way and ordered, `kitty_mod` expanded, lower case.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Kitty's default `kitty_mod`.
const DEFAULT_KITTY_MOD: &str = "ctrl+shift";
/// How deep `include` lines are followed.
const MAX_INCLUDE_DEPTH: usize = 5;

/// One `map` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KittyMapping {
    /// The key it binds (the first key of a sequence), normalized; see [`normalize_key`].
    pub key: String,
    pub file: PathBuf,
    /// 1-based line number in `file`.
    pub line: usize,
    /// The action runs `taskvoice … --overlay`.
    pub taskvoice_overlay: bool,
}

struct RawMap {
    key: String,
    file: PathBuf,
    line: usize,
    action: String,
}

/// Every `map` line in `conf` and the files it includes, in order. A missing `conf` has none;
/// an included file that cannot be read is skipped.
pub(crate) fn read_mappings(conf: &Path) -> io::Result<Vec<KittyMapping>> {
    let text = match fs::read_to_string(conf) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut maps = Vec::new();
    let mut kitty_mod = DEFAULT_KITTY_MOD.to_string();
    collect(conf, &text, 0, &mut maps, &mut kitty_mod);
    Ok(maps
        .into_iter()
        .map(|raw| KittyMapping {
            key: normalize_key(&raw.key, &kitty_mod),
            taskvoice_overlay: raw.action.contains("taskvoice") && raw.action.contains("--overlay"),
            file: raw.file,
            line: raw.line,
        })
        .collect())
}

fn collect(file: &Path, text: &str, depth: usize, maps: &mut Vec<RawMap>, kitty_mod: &mut String) {
    let dir = file.parent().unwrap_or(Path::new("."));
    for (index, line) in text.lines().enumerate() {
        let mut tokens = line.split_whitespace();
        match tokens.next() {
            Some("map") => {
                let mut key = None;
                while let Some(token) = tokens.next() {
                    if let Some(option) = token.strip_prefix("--") {
                        if !option.contains('=') {
                            tokens.next();
                        }
                        continue;
                    }
                    key = Some(token);
                    break;
                }
                if let Some(key) = key {
                    maps.push(RawMap {
                        key: key.split('>').next().unwrap_or(key).to_string(),
                        file: file.to_path_buf(),
                        line: index + 1,
                        action: tokens.collect::<Vec<_>>().join(" "),
                    });
                }
            }
            Some("kitty_mod") => {
                if let Some(value) = tokens.next() {
                    *kitty_mod = value.to_string();
                }
            }
            Some(directive @ ("include" | "globinclude")) if depth < MAX_INCLUDE_DEPTH => {
                let rest = line.trim_start()[directive.len()..].trim();
                for included in included_files(dir, rest, directive == "globinclude") {
                    if let Ok(text) = fs::read_to_string(&included) {
                        collect(&included, &text, depth + 1, maps, kitty_mod);
                    }
                }
            }
            _ => {}
        }
    }
}

/// The files an `include` (one path) or `globinclude` (a pattern whose last part may hold `*`
/// and `?`) names, relative to `dir`, with `~` expanded.
fn included_files(dir: &Path, raw: &str, glob: bool) -> Vec<PathBuf> {
    let expanded = match raw.strip_prefix("~/") {
        Some(rest) => match crate::config::home_dir() {
            Ok(home) => home.join(rest),
            Err(_) => return Vec::new(),
        },
        None => PathBuf::from(raw),
    };
    let path = dir.join(expanded);
    if !glob {
        return vec![path];
    }
    let (Some(parent), Some(pattern)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| wildcard_match(pattern, name))
        })
        .map(|entry| entry.path())
        .collect();
    files.sort();
    files
}

/// `*` and `?` wildcard matching, as in a shell glob's last part (iterative linear-space matcher
/// avoiding exponential backtracking on repeated `*`).
fn wildcard_match(pattern: &str, name: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let txt: Vec<char> = name.chars().collect();
    let (mut p, mut t) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while t < txt.len() {
        if p < pat.len() && (pat[p] == '?' || pat[p] == txt[t]) {
            p += 1;
            t += 1;
        } else if p < pat.len() && pat[p] == '*' {
            star = Some((p, t));
            p += 1;
        } else if let Some((star_p, star_t)) = star {
            p = star_p + 1;
            t = star_t + 1;
            star = Some((star_p, t));
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == '*' {
        p += 1;
    }
    p == pat.len()
}

/// `raw` (such as `kitty_mod+V` or `shift+control+v`) with modifiers named one way, in a fixed
/// order, `kitty_mod` expanded, and in lower case: `ctrl+shift+v`.
pub(crate) fn normalize_key(raw: &str, kitty_mod: &str) -> String {
    const ORDER: [&str; 6] = ["ctrl", "alt", "shift", "super", "hyper", "meta"];
    let lower = raw.to_lowercase();
    let mut parts: Vec<&str> = lower.split('+').filter(|p| !p.is_empty()).collect();
    let Some(key) = parts.pop() else {
        return lower;
    };
    let mod_lower = kitty_mod.to_lowercase();
    let mut modifiers = Vec::new();
    for part in parts {
        let named: Vec<&str> = if part == "kitty_mod" {
            mod_lower.split('+').collect()
        } else {
            vec![part]
        };
        for name in named {
            let canonical = match name {
                "control" | "ctrl" | "⌃" => "ctrl",
                "alt" | "opt" | "option" | "⌥" => "alt",
                "shift" | "⇧" => "shift",
                "super" | "cmd" | "command" | "⌘" => "super",
                other => other,
            };
            if !modifiers.contains(&canonical) {
                modifiers.push(canonical);
            }
        }
    }
    modifiers.sort_by_key(|m| ORDER.iter().position(|o| o == m).unwrap_or(ORDER.len()));
    modifiers.push(key);
    modifiers.join("+")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn keys_compare_in_one_form() {
        for (raw, kitty_mod, normal) in [
            ("ctrl+shift+v", "ctrl+shift", "ctrl+shift+v"),
            ("kitty_mod+V", "ctrl+shift", "ctrl+shift+v"),
            ("shift+control+v", "ctrl+shift", "ctrl+shift+v"),
            ("kitty_mod+d", "ctrl+alt", "ctrl+alt+d"),
            ("cmd+shift+i", "ctrl+shift", "shift+super+i"),
            ("ctrl+shift+alt+d", "ctrl+shift", "ctrl+alt+shift+d"),
            ("opt+ctrl+shift+d", "ctrl+shift", "ctrl+alt+shift+d"),
        ] {
            assert_eq!(normalize_key(raw, kitty_mod), normal, "{raw}");
        }
    }

    #[test]
    fn mappings_come_from_includes_with_kitty_mod_options_and_sequences() {
        let tmp = TempDir::new().unwrap();
        let conf = tmp.path().join("kitty.conf");
        fs::create_dir_all(tmp.path().join("keys.d")).unwrap();
        fs::write(
            &conf,
            "# map ctrl+shift+y commented\nkitty_mod ctrl+alt\nmap kitty_mod+d new_window\ninclude extra.conf\nglobinclude keys.d/*.conf\ninclude missing.conf\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join("extra.conf"),
            "map --when-focus-on var:in_editor ctrl+shift+i paste\nmap ctrl+shift+a>m set_background_opacity +0.1\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join("keys.d/tv.conf"),
            "map ctrl+shift+v launch --type=overlay taskvoice --overlay\n",
        )
        .unwrap();
        fs::write(tmp.path().join("keys.d/skip.txt"), "map ctrl+shift+m x\n").unwrap();

        let maps = read_mappings(&conf).unwrap();
        let keys: Vec<(&str, bool)> = maps
            .iter()
            .map(|m| (m.key.as_str(), m.taskvoice_overlay))
            .collect();
        assert_eq!(
            keys,
            [
                ("ctrl+alt+d", false),
                ("ctrl+shift+i", false),
                ("ctrl+shift+a", false),
                ("ctrl+shift+v", true),
            ]
        );
        assert_eq!(maps[1].file, tmp.path().join("extra.conf"));
        assert_eq!(maps[1].line, 1);

        assert!(
            read_mappings(&tmp.path().join("none.conf"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn includes_that_loop_stop() {
        let tmp = TempDir::new().unwrap();
        let conf = tmp.path().join("kitty.conf");
        fs::write(&conf, "include kitty.conf\nmap ctrl+shift+d x\n").unwrap();
        let maps = read_mappings(&conf).unwrap();
        assert_eq!(maps.len(), MAX_INCLUDE_DEPTH + 1);
    }

    #[test]
    fn wildcards_match_like_a_shell() {
        assert!(wildcard_match("*.conf", "keys.conf"));
        assert!(wildcard_match("k?ys.conf", "keys.conf"));
        assert!(!wildcard_match("*.conf", "keys.txt"));
        assert!(wildcard_match("*", ""));

        // Pathological backtracking pattern completes in linear time.
        let started = std::time::Instant::now();
        let pattern = "*a".repeat(20) + "b";
        let text = "a".repeat(200);
        assert!(!wildcard_match(&pattern, &text));
        assert!(started.elapsed() < std::time::Duration::from_millis(200));
    }
}
