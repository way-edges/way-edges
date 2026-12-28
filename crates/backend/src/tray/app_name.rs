use std::{
    collections::HashMap,
    path::Path,
    sync::LazyLock,
};

use zbus::{fdo::DBusProxy, names::BusName};

/// Resolve a human-readable application name for a D-Bus sender (e.g. `:1.7879` or
/// `org.freedesktop.StatusNotifierItem-123-1`) via its Unix PID, `/proc`, and `.desktop` entries.
pub(super) async fn resolve_app_name(
    dbus_proxy: Option<&DBusProxy<'_>>,
    dest: &str,
) -> Option<String> {
    let proxy = dbus_proxy?;
    let raw_name = dest.split('/').next().unwrap_or(dest);
    let bus_name = BusName::try_from(raw_name).ok()?;
    let pid = proxy.get_connection_unix_process_id(bus_name).await.ok()?;

    tokio::task::spawn_blocking(move || resolve_app_name_from_pid(pid))
        .await
        .ok()
        .flatten()
}

fn resolve_app_name_from_pid(pid: u32) -> Option<String> {
    let exe_name = read_exe_name(pid);
    let comm = read_comm(pid);
    let cmdline = read_cmdline_args(pid);

    let candidates = collect_process_candidates(exe_name.as_deref(), comm.as_deref(), &cmdline);
    if let Some(desktop_name) = lookup_desktop_name(&candidates) {
        return Some(desktop_name);
    }

    candidates
        .into_iter()
        .next()
        .or(comm)
        .or(exe_name)
}

fn read_exe_name(pid: u32) -> Option<String> {
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    let name = exe.file_name()?.to_str()?;
    let name = name.strip_suffix(" (deleted)").unwrap_or(name).trim();
    (!name.is_empty()).then(|| name.to_string())
}

fn read_comm(pid: u32) -> Option<String> {
    let raw = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let name = raw.trim();
    (!name.is_empty()).then(|| name.to_string())
}

fn read_cmdline_args(pid: u32) -> Vec<String> {
    let Ok(bytes) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
        return Vec::new();
    };
    bytes
        .split(|&b| b == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect()
}

fn is_generic_runtime(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "sh" | "bash"
            | "zsh"
            | "fish"
            | "dash"
            | "env"
            | "python"
            | "python2"
            | "python3"
            | "node"
            | "nodejs"
            | "deno"
            | "bun"
            | "electron"
            | "java"
            | "javaw"
            | "perl"
            | "ruby"
            | "php"
            | "lua"
            | "wine"
            | "wine64"
            | "mono"
            | "dotnet"
    ) || lower
        .strip_prefix("python")
        .is_some_and(|rest| rest.chars().all(|c| c.is_ascii_digit() || c == '.'))
        || lower
            .strip_prefix("electron")
            .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
}

fn extract_target_from_arg(arg: &str) -> Option<String> {
    let path = Path::new(arg);
    let file_name = path.file_name()?.to_str()?.trim();
    if file_name.is_empty() {
        return None;
    }

    let lower = file_name.to_ascii_lowercase();
    if matches!(lower.as_str(), "app.asar" | "main.js" | "index.js") {
        let mut parent = path.parent();
        while let Some(dir) = parent {
            let Some(dir_name) = dir.file_name().and_then(|s| s.to_str()) else {
                break;
            };
            if !matches!(
                dir_name.to_ascii_lowercase().as_str(),
                "resources" | "app" | "lib" | "lib64" | "usr" | "opt" | "share"
            ) {
                return Some(dir_name.to_string());
            }
            parent = dir.parent();
        }
        return None;
    }

    let candidate = if matches!(
        path.extension()
            .and_then(|s| s.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("py" | "sh" | "js" | "mjs" | "cjs" | "rb" | "pl" | "jar")
    ) {
        path.file_stem()?.to_str()?
    } else {
        file_name
    };

    let candidate = candidate.trim();
    (!candidate.is_empty()).then(|| candidate.to_string())
}

fn collect_process_candidates(
    exe_name: Option<&str>,
    comm: Option<&str>,
    cmdline: &[String],
) -> Vec<String> {
    let mut candidates = Vec::new();
    let mut push_unique = |name: &str| {
        let name = name.trim();
        if name.is_empty() || is_generic_runtime(name) {
            return;
        }
        if !candidates
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(name))
        {
            candidates.push(name.to_string());
        }
    };

    let exe_is_generic = exe_name.is_some_and(is_generic_runtime);
    if let Some(exe) = exe_name {
        push_unique(exe);
    }

    if let Some(arg0) = cmdline.first() {
        if let Some(name) = Path::new(arg0).file_name().and_then(|s| s.to_str()) {
            push_unique(name);
        }
    }

    if exe_is_generic {
        if let Some(script_arg) = cmdline.iter().skip(1).find(|arg| !arg.starts_with('-')) {
            if let Some(target) = extract_target_from_arg(script_arg) {
                push_unique(&target);
            }
        }
    }

    if let Some(comm) = comm {
        push_unique(comm);
    }

    candidates
}

#[derive(Debug, Default)]
struct DesktopEntryInfo {
    name: String,
    wm_class: Option<String>,
    exec_tokens: Vec<String>,
    no_display: bool,
}

fn parse_exec_tokens(exec: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes: Option<char> = None;
    let mut escaped = false;

    for ch in exec.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes != Some('\'') => escaped = true,
            '"' | '\'' if in_quotes.is_none() => in_quotes = Some(ch),
            q if in_quotes == Some(q) => in_quotes = None,
            c if c.is_whitespace() && in_quotes.is_none() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }

    // Skip leading `env` and `KEY=VALUE` assignments.
    let mut idx = 0;
    while idx < tokens.len() {
        let tok = &tokens[idx];
        if tok == "env" || Path::new(tok).file_name().and_then(|s| s.to_str()) == Some("env") {
            idx += 1;
            continue;
        }
        if tok.contains('=') && !tok.starts_with('/') && !tok.starts_with('-') {
            idx += 1;
            continue;
        }
        break;
    }

    let mut out = Vec::new();
    if let Some(cmd) = tokens.get(idx) {
        if let Some(name) = Path::new(cmd).file_name().and_then(|s| s.to_str()) {
            if !is_generic_runtime(name) {
                out.push(name.to_string());
            } else if let Some(next_arg) = tokens[idx + 1..]
                .iter()
                .find(|arg| !arg.starts_with('-') && !arg.starts_with('%'))
            {
                if let Some(target) = extract_target_from_arg(next_arg) {
                    out.push(target);
                }
            }
        }
    }
    out
}

fn parse_desktop_entry(content: &str) -> Option<DesktopEntryInfo> {
    let mut lines = content.lines().map(str::trim);
    lines.find(|line| *line == "[Desktop Entry]")?;

    let mut name = None;
    let mut wm_class = None;
    let mut exec_tokens = Vec::new();
    let mut no_display = false;

    for line in lines.take_while(|line| !line.starts_with('[')) {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match key.trim() {
            "Name" => name = Some(value.to_string()),
            "StartupWMClass" => wm_class = Some(value.to_string()),
            "Exec" => exec_tokens.extend(parse_exec_tokens(value)),
            "TryExec" => {
                if let Some(bin) = Path::new(value).file_name().and_then(|s| s.to_str()) {
                    if !is_generic_runtime(bin) {
                        exec_tokens.push(bin.to_string());
                    }
                }
            }
            "NoDisplay" => no_display = value.eq_ignore_ascii_case("true"),
            _ => {}
        }
    }

    Some(DesktopEntryInfo {
        name: name?,
        wm_class,
        exec_tokens,
        no_display,
    })
}

#[derive(Default)]
struct DesktopNameIndex {
    by_stem: HashMap<String, (bool, String)>,
    by_exec: HashMap<String, (bool, String)>,
    by_wm_class: HashMap<String, (bool, String)>,
}

impl DesktopNameIndex {
    fn insert_entry(map: &mut HashMap<String, (bool, String)>, key: &str, no_display: bool, name: &str) {
        let key = key.trim().to_ascii_lowercase();
        if key.is_empty() {
            return;
        }
        match map.get(&key) {
            Some((existing_no_display, _)) if !*existing_no_display || no_display => {}
            _ => {
                map.insert(key, (no_display, name.to_string()));
            }
        }
    }

    fn build() -> Self {
        let mut index = Self::default();
        for path in xdg::BaseDirectories::new().list_data_files_once("applications") {
            if path.extension().is_none_or(|ext| ext != "desktop") || !path.is_file() {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Some(info) = parse_desktop_entry(&content) else {
                continue;
            };
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                Self::insert_entry(&mut index.by_stem, stem, info.no_display, &info.name);
            }
            for token in &info.exec_tokens {
                Self::insert_entry(&mut index.by_exec, token, info.no_display, &info.name);
            }
            if let Some(wm_class) = &info.wm_class {
                Self::insert_entry(&mut index.by_wm_class, wm_class, info.no_display, &info.name);
            }
        }
        index
    }

    fn lookup(&self, candidates: &[String]) -> Option<String> {
        for candidate in candidates {
            let key = candidate.to_ascii_lowercase();
            if let Some((_, name)) = self
                .by_stem
                .get(&key)
                .or_else(|| self.by_exec.get(&key))
                .or_else(|| self.by_wm_class.get(&key))
            {
                return Some(name.clone());
            }
        }
        None
    }
}

fn lookup_desktop_name(candidates: &[String]) -> Option<String> {
    if candidates.is_empty() {
        return None;
    }

    let dirs = xdg::BaseDirectories::new();
    for candidate in candidates {
        if candidate.contains('/') {
            continue;
        }
        let mut desktop_names = vec![format!("applications/{candidate}.desktop")];
        let lower = candidate.to_ascii_lowercase();
        if lower != *candidate {
            desktop_names.push(format!("applications/{lower}.desktop"));
        }
        for rel_path in desktop_names {
            if let Some(path) = dirs.find_data_file(rel_path) {
                if let Ok(content) = std::fs::read_to_string(path) {
                    if let Some(info) = parse_desktop_entry(&content) {
                        if !info.no_display {
                            return Some(info.name);
                        }
                    }
                }
            }
        }
    }

    static INDEX: LazyLock<DesktopNameIndex> = LazyLock::new(DesktopNameIndex::build);
    INDEX.lookup(candidates)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_candidates_for_native_and_runtime_processes() {
        let native = collect_process_candidates(
            Some("tuxedo-control-center"),
            Some("tuxedo-control-"),
            &["/opt/tuxedo-control-center/tuxedo-control-center".into(), "--tray".into()],
        );
        assert_eq!(native, vec!["tuxedo-control-center", "tuxedo-control-"]);

        let python = collect_process_candidates(
            Some("python3.14"),
            Some("blueman-tray"),
            &["/usr/bin/python".into(), "/usr/bin/blueman-tray".into()],
        );
        assert_eq!(python, vec!["blueman-tray"]);

        let electron = collect_process_candidates(
            Some("electron34"),
            Some("electron"),
            &[
                "/usr/lib/electron34/electron".into(),
                "--ozone-platform=wayland".into(),
                "/usr/lib/wechat/resources/app.asar".into(),
            ],
        );
        assert_eq!(electron, vec!["wechat"]);
    }

    #[test]
    fn parses_desktop_entry_name_exec_and_wm_class() {
        let content = "\
[Desktop Entry]
Name=QQ
Exec=env WAYLAND_DISPLAY=wayland-1 \"/opt/QQ/qq\" %U
StartupWMClass=QQ
[Desktop Action Quit]
Name=Quit QQ
";
        let info = parse_desktop_entry(content).unwrap();
        assert_eq!(info.name, "QQ");
        assert_eq!(info.wm_class.as_deref(), Some("QQ"));
        assert_eq!(info.exec_tokens, vec!["qq"]);
        assert!(!info.no_display);
    }

    #[test]
    fn desktop_index_prefers_visible_entries_over_no_display() {
        let mut index = DesktopNameIndex::default();
        DesktopNameIndex::insert_entry(&mut index.by_exec, "qq", true, "QQ Helper");
        DesktopNameIndex::insert_entry(&mut index.by_exec, "qq", false, "QQ");
        assert_eq!(index.lookup(&["qq".into()]).as_deref(), Some("QQ"));
    }
}
