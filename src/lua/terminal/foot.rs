//! Resolves Foot font settings and checks their glyph coverage off the editor thread.

use std::{
    collections::HashSet,
    env,
    ffi::OsStr,
    fs::{self, File},
    io::Read as _,
    os::unix::ffi::OsStrExt as _,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{process::Command, runtime::Handle};

use crate::lua::{
    query::RefreshTarget,
    symbols::{FontCoverage, GlyphMask},
};

const MAX_CONFIG_FILES: usize = 32;
const MAX_CONFIG_BYTES: u64 = 64 * 1024;
const MAX_FONTS: usize = 8;
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(super) struct Invocation {
    config: Option<PathBuf>,
    overrides: FontSettings,
}

impl Invocation {
    pub(super) fn from_ancestors() -> Option<Self> {
        let mut pid = nix::unistd::getppid().as_raw();
        for _ in 0..24 {
            if pid <= 1 {
                break;
            }
            let proc = PathBuf::from(format!("/proc/{pid}"));
            if let Ok(executable) = fs::read_link(proc.join("exe")) {
                match executable.file_name().and_then(OsStr::to_str) {
                    Some("foot" | "footclient") => {
                        let data = fs::read(proc.join("cmdline")).ok()?;
                        let cwd = fs::read_link(proc.join("cwd")).ok();
                        let args = data.split(|byte| *byte == 0).skip(1).map(OsStr::from_bytes);
                        return Some(Self::parse(args, cwd.as_deref()));
                    }
                    Some(
                        "alacritty"
                        | "xterm"
                        | "kitty"
                        | "ghostty"
                        | "wezterm-gui"
                        | "konsole"
                        | "gnome-terminal-server"
                        | "ptyxis"
                        | "tmux"
                        | "screen"
                        | "sshd",
                    ) => break,
                    _ => {}
                }
            }
            let status = fs::read_to_string(proc.join("status")).ok()?;
            pid = status
                .lines()
                .find_map(|line| line.strip_prefix("PPid:"))?
                .trim()
                .parse()
                .ok()?;
        }
        None
    }

    fn parse<'a>(mut args: impl Iterator<Item = &'a OsStr>, cwd: Option<&Path>) -> Self {
        let mut invocation = Self::default();
        while let Some(arg) = args.next().and_then(OsStr::to_str) {
            if arg == "--" || !arg.starts_with('-') {
                break;
            }
            let (option, inline) = match arg.split_once('=') {
                Some((key, value)) if key.starts_with("--") => (key, Some(value)),
                _ if !arg.starts_with("--") && arg.is_ascii() && arg.len() > 2 => {
                    (&arg[..2], Some(&arg[2..]))
                }
                _ => (arg, None),
            };
            let mut value = || inline.or_else(|| args.next().and_then(OsStr::to_str));
            match option {
                "-c" | "--config" => {
                    if let Some(path) = value().map(Path::new) {
                        invocation.config =
                            Some(cwd.map_or_else(|| path.into(), |cwd| cwd.join(path)));
                    }
                }
                "-f" | "--font" => invocation.overrides.regular = value().map(str::to_owned),
                "-o" | "--override" => {
                    if let Some((key, value)) = value().and_then(|entry| entry.split_once('=')) {
                        invocation
                            .overrides
                            .set(key.strip_prefix("main.").unwrap_or(key), value);
                    }
                }
                "-t"
                | "--term"
                | "-T"
                | "--title"
                | "-a"
                | "--app-id"
                | "--class"
                | "-D"
                | "--working-directory"
                | "-w"
                | "--window-size-pixels"
                | "-W"
                | "--window-size-chars"
                | "--toplevel-tag"
                | "-l"
                | "--log-level"
                | "--log-colorize"
                | "--server-socket" => {
                    value();
                }
                _ => {}
            }
        }
        invocation
    }

    fn fonts(&self, home: Option<&Path>) -> FontSettings {
        let mut fonts = FontSettings::default();
        let config = self.config.clone().or_else(|| default_config(home));
        if let Some(config) = config {
            let mut remaining = MAX_CONFIG_FILES;
            fonts.read_config(&config, home, &mut HashSet::new(), &mut remaining);
        }
        fonts.regular = self.overrides.regular.clone().or(fonts.regular);
        fonts.bold = self.overrides.bold.clone().or(fonts.bold);
        fonts
    }
}

fn default_config(home: Option<&Path>) -> Option<PathBuf> {
    let user_config = env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.map(|home| home.join(".config")));
    let system = env::var_os("XDG_CONFIG_DIRS")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "/etc/xdg".into());
    user_config
        .into_iter()
        .chain(env::split_paths(&system))
        .map(|dir| dir.join("foot/foot.ini"))
        .find(|path| path.is_file())
}

#[derive(Default)]
struct FontSettings {
    regular: Option<String>,
    bold: Option<String>,
}

impl FontSettings {
    fn set(&mut self, key: &str, value: &str) {
        let target = match key {
            "font" => &mut self.regular,
            "font-bold" => &mut self.bold,
            _ => return,
        };
        *target = Some(value.to_owned());
    }

    fn read_config(
        &mut self,
        path: &Path,
        home: Option<&Path>,
        active: &mut HashSet<PathBuf>,
        remaining: &mut usize,
    ) {
        if *remaining == 0 || !path.is_file() {
            return;
        }
        let Ok(path) = path.canonicalize() else {
            return;
        };
        if active.contains(&path) {
            return;
        }
        *remaining -= 1;
        let mut text = String::new();
        if File::open(&path)
            .and_then(|file| file.take(MAX_CONFIG_BYTES + 1).read_to_string(&mut text))
            .is_err()
            || text.len() as u64 > MAX_CONFIG_BYTES
        {
            return;
        }
        active.insert(path.clone());
        let mut main = true;
        for line in text.lines().map(str::trim) {
            if line.starts_with('#') {
                continue;
            }
            if let Some(section) = line
                .strip_prefix('[')
                .and_then(|line| line.strip_suffix(']'))
            {
                main = section.trim() == "main";
                continue;
            }
            if !main {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|value| value.strip_suffix('"'))
                .unwrap_or(value);
            if key.trim() == "include" {
                let value = value.strip_prefix('-').unwrap_or(value);
                if let Some(path) = Path::new(value)
                    .is_absolute()
                    .then(|| PathBuf::from(value))
                    .or_else(|| {
                        home.zip(value.strip_prefix("~/"))
                            .map(|(home, path)| home.join(path))
                    })
                {
                    self.read_config(&path, home, active, remaining);
                }
            } else {
                self.set(key.trim(), value);
            }
        }
        active.remove(&path);
    }

    async fn coverage(&self) -> FontCoverage {
        let normal = self
            .regular
            .as_deref()
            .filter(|font| !font.is_empty())
            .unwrap_or("monospace");
        let bold = self.bold.as_deref().filter(|font| !font.is_empty());
        let (regular, bold) = tokio::join!(
            font_coverage(normal, false),
            font_coverage(bold.unwrap_or(normal), bold.is_none()),
        );
        FontCoverage { regular, bold }
    }
}

fn font_patterns(fonts: &str) -> impl Iterator<Item = &str> {
    let mut escaped = false;
    fonts
        .split(move |ch| {
            let separator = ch == ',' && !escaped;
            escaped = ch == '\\' && !escaped;
            separator
        })
        .map(str::trim)
        .filter(|font| !font.is_empty())
        .take(MAX_FONTS)
}

async fn font_coverage(fonts: &str, derive_bold: bool) -> GlyphMask {
    let mut coverage = GlyphMask::default();
    for (index, font) in font_patterns(fonts).enumerate() {
        let pattern = if derive_bold {
            format!("{font}:weight=bold")
        } else {
            font.to_owned()
        };
        let mut command = Command::new("fc-match");
        if index == 0 {
            // Foot asks Fontconfig for dynamic fallbacks of the primary font.
            command.arg("--sort");
        }
        let result = command
            .args(["--format=%{charset}\n", "--", &pattern])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true)
            .output()
            .await;
        if let Ok(output) = result
            && output.status.success()
            && let Ok(charset) = std::str::from_utf8(&output.stdout)
        {
            coverage.merge(charset_mask(charset));
        }
    }
    coverage
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foot_font_settings_follow_includes_sections_and_launch_overrides() -> std::io::Result<()> {
        let home = tempfile::tempdir()?;
        let main = home.path().join("foot.ini");
        let theme = home.path().join("theme.ini");
        fs::write(
            &theme,
            "font=Included:size=12\nfont-bold=Included Bold\n[csd]\nfont=Titlebar\n",
        )?;
        fs::write(
            &main,
            "[main]\ninclude=~/theme.ini\ninclude=-~/missing.ini\nfont=JetBrainsMono Nerd Font:size=9\n[csd]\nfont=Titlebar\n",
        )?;
        let invocation =
            |options: &[&str]| Invocation::parse(options.iter().map(OsStr::new), Some(home.path()));
        let fonts = invocation(&["-c", "foot.ini"]).fonts(Some(home.path()));
        assert_eq!(
            fonts.regular.as_deref(),
            Some("JetBrainsMono Nerd Font:size=9")
        );
        assert_eq!(fonts.bold.as_deref(), Some("Included Bold"));

        let fonts = invocation(&[
            "--config=foot.ini",
            "-f",
            "Alternate",
            "-o",
            "main.font-bold=Override",
            "--",
            "blush",
            "-f",
            "Not a Foot argument",
        ])
        .fonts(Some(home.path()));
        assert_eq!(fonts.regular.as_deref(), Some("Alternate"));
        assert_eq!(fonts.bold.as_deref(), Some("Override"));
        assert_eq!(
            font_patterns(r"Two\, Words:size=9, Icons").collect::<Vec<_>>(),
            [r"Two\, Words:size=9", "Icons"]
        );
        Ok(())
    }
}

fn charset_mask(charset: &str) -> GlyphMask {
    GlyphMask::matching(|point| {
        let point = u32::from(point);
        charset.split_ascii_whitespace().any(|field| {
            let (first, last) = field.split_once('-').unwrap_or((field, field));
            matches!((u32::from_str_radix(first, 16), u32::from_str_radix(last, 16)),
                (Ok(first), Ok(last)) if (first..=last).contains(&point))
        })
    })
}

pub(super) struct FontProbe(Arc<Mutex<ProbeState>>);

#[derive(Default)]
struct ProbeState {
    result: Option<FontCoverage>,
    refresh: Option<RefreshTarget>,
}

impl FontProbe {
    pub(super) fn start(invocation: Invocation) -> Option<Self> {
        let runtime = Handle::try_current().ok()?;
        let home = env::var_os("HOME").map(PathBuf::from);
        let state = Arc::new(Mutex::new(ProbeState::default()));
        let worker = Arc::downgrade(&state);
        runtime.spawn(async move {
            let coverage = tokio::time::timeout(PROBE_TIMEOUT, async {
                let fonts = tokio::task::spawn_blocking(move || invocation.fonts(home.as_deref()))
                    .await
                    .ok()?;
                Some(fonts.coverage().await)
            })
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
            if let Some(state) = worker.upgrade() {
                let refresh = {
                    let mut state = state.lock().expect("Foot font probe");
                    state.result = Some(coverage);
                    state.refresh.take()
                };
                if let Some(refresh) = refresh {
                    refresh.notify();
                }
            }
        });
        Some(Self(state))
    }

    pub(super) fn coverage(&self) -> Option<FontCoverage> {
        self.0.lock().expect("Foot font probe").result
    }

    pub(super) fn refresh_when_ready(&self, refresh: RefreshTarget) {
        let mut state = self.0.lock().expect("Foot font probe");
        if state.result.is_none() {
            state.refresh = Some(refresh);
        }
    }
}
