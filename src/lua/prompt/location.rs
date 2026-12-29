//! Supplies the prompt with cached home and mounted-volume facts for the current directory.

#[cfg(target_os = "linux")]
mod linux;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use super::{
    super::{query::RefreshTarget, symbols},
    probe,
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum VolumeKind {
    #[default]
    Unknown,
    #[cfg(target_os = "linux")]
    Local,
    #[cfg(target_os = "linux")]
    Usb,
    #[cfg(target_os = "linux")]
    Nfs,
    #[cfg(target_os = "linux")]
    Smb,
    #[cfg(target_os = "linux")]
    Sshfs,
}

impl VolumeKind {
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            #[cfg(target_os = "linux")]
            Self::Local => "local",
            #[cfg(target_os = "linux")]
            Self::Usb => "external",
            #[cfg(target_os = "linux")]
            Self::Nfs | Self::Smb | Self::Sshfs => "network",
        }
    }

    pub(super) const fn volume_type(self) -> &'static str {
        match self {
            #[cfg(target_os = "linux")]
            Self::Usb => "usb",
            #[cfg(target_os = "linux")]
            Self::Nfs => "nfs",
            #[cfg(target_os = "linux")]
            Self::Smb => "smb",
            #[cfg(target_os = "linux")]
            Self::Sshfs => "sshfs",
            other => other.name(),
        }
    }

    const fn decoration(self) -> Option<(&'static str, &'static str)> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Usb => Some(("drive.external", "[USB]")),
            #[cfg(target_os = "linux")]
            Self::Nfs => Some(("drive.network", "[NFS]")),
            #[cfg(target_os = "linux")]
            Self::Smb => Some(("drive.network", "[SMB]")),
            #[cfg(target_os = "linux")]
            Self::Sshfs => Some(("drive.network", "[SSHFS]")),
            #[cfg(target_os = "linux")]
            Self::Local => None,
            Self::Unknown => None,
        }
    }
}

#[derive(Default)]
pub(super) struct Volume {
    pub kind: VolumeKind,
    pub mount_point: Option<PathBuf>,
    pub filesystem: Option<String>,
}

pub(super) struct Location {
    pub at_home: bool,
    username: Option<Arc<Option<String>>>,
    pub volume: Option<Arc<Volume>>,
}

impl Location {
    pub(super) fn username(&self) -> Option<&str> {
        self.username.as_deref()?.as_deref()
    }

    pub(super) fn decorate(&self, path: String, symbols: symbols::Selection) -> String {
        if let Some((key, label)) = self
            .volume
            .as_deref()
            .and_then(|volume| volume.kind.decoration())
        {
            let prefix = symbols
                .icon(key, true)
                .expect("built-in volume symbol")
                .unwrap_or(label);
            return format!("{prefix} {path}");
        }
        let key = if self.at_home { "home" } else { "folder" };
        let Some(icon) = symbols.icon(key, true).expect("built-in directory symbol") else {
            return path;
        };
        if self.at_home {
            return self
                .username()
                .map_or_else(|| icon.to_owned(), |user| format!("{icon} {user}"));
        }
        format!("{icon} {path}")
    }
}

#[derive(Default)]
pub(super) struct Cache {
    #[cfg(target_os = "linux")]
    volumes: Arc<probe::Cache<PathBuf, Volume>>,
    username: Arc<probe::Cache<(), Option<String>>>,
}

impl Cache {
    pub(super) fn username(&self, refresh: Option<RefreshTarget>) -> Option<Arc<Option<String>>> {
        self.username.get((), Duration::MAX, refresh, |_| {
            whoami::username()
                .ok()
                .filter(|name| !name.is_empty() && !name.chars().any(char::is_control))
        })
    }

    pub(super) fn lookup(
        &self,
        cwd: &Path,
        home: Option<&str>,
        show_username: bool,
        refresh: Option<RefreshTarget>,
    ) -> Location {
        let at_home = home.is_some_and(|home| !home.is_empty() && cwd == Path::new(home));
        #[cfg(target_os = "linux")]
        let volume = self.volumes.get(
            cwd.to_path_buf(),
            Duration::from_secs(2),
            refresh.clone(),
            |path| linux::volume(path),
        );
        #[cfg(not(target_os = "linux"))]
        let volume = None;
        let username = (at_home && show_username)
            .then(|| self.username(refresh))
            .flatten();
        Location {
            at_home,
            username,
            volume,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_name_replaces_the_tilde_only_when_a_home_icon_is_available() {
        let location = Location {
            at_home: true,
            username: Some(Arc::new(Some("fixture-user".into()))),
            volume: None,
        };
        let terminal = super::super::super::terminal::Capabilities::default();
        assert_eq!(
            location.decorate(
                "~".into(),
                terminal.select(symbols::Mode::Ascii, Default::default())
            ),
            "~"
        );
        assert_eq!(
            location.decorate(
                "~".into(),
                terminal.select(symbols::Mode::Nerd, Default::default())
            ),
            "\u{f015} fixture-user"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_home_on_a_network_mount_uses_the_network_icon_and_keeps_the_path() {
        let location = Location {
            at_home: true,
            username: Some(Arc::new(Some("fixture-user".into()))),
            volume: Some(Arc::new(Volume {
                kind: VolumeKind::Nfs,
                ..Volume::default()
            })),
        };
        let terminal = super::super::super::terminal::Capabilities::default();
        assert_eq!(
            location.decorate(
                "~".into(),
                terminal.select(symbols::Mode::Ascii, Default::default())
            ),
            "[NFS] ~"
        );
        let branch_only = symbols::GlyphMask::matching(|glyph| glyph == '\u{e0a0}');
        let partial_coverage = symbols::Selection {
            mode: symbols::Mode::Nerd,
            source: "fontconfig",
            coverage: Some(symbols::FontCoverage {
                regular: branch_only,
                bold: branch_only,
            }),
        };
        assert_eq!(location.decorate("~".into(), partial_coverage), "[NFS] ~");
        assert_eq!(
            location.decorate(
                "~".into(),
                terminal.select(symbols::Mode::Nerd, Default::default())
            ),
            "\u{f6ff} ~"
        );
    }
}
