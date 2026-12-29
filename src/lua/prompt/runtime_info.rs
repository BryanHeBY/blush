//! Shares language detection and asynchronous version probes between prompt modules and Lua.

use std::{path::Path, sync::Arc, time::Duration};

use mlua::{Lua, Table};

use super::{Context, Runtime, layout::literal, modules::Outcome, project::Directory};

#[derive(Clone, Copy)]
pub(super) enum RuntimeKind {
    Python,
    Node,
    Rust,
    Go,
    Nix,
}

struct Spec {
    label: &'static str,
    files: &'static [&'static str],
    extensions: &'static [&'static str],
    command: &'static [&'static str],
    version_word: usize,
}

enum Evidence<'a> {
    Environment {
        variable: &'static str,
        value: &'a str,
    },
    Project(Arc<Directory>),
}

enum Version {
    NotApplicable,
    Pending,
    Ready(Option<String>),
    Unavailable(String),
}

struct Detection<'a> {
    spec: Spec,
    evidence: Evidence<'a>,
    version: Version,
}

impl RuntimeKind {
    pub(super) fn parse(name: &str) -> mlua::Result<Self> {
        match name {
            "python" => Ok(Self::Python),
            "node" => Ok(Self::Node),
            "rust" => Ok(Self::Rust),
            "go" => Ok(Self::Go),
            "nix" => Ok(Self::Nix),
            _ => Err(mlua::Error::runtime(format!(
                "unknown prompt runtime: {name}"
            ))),
        }
    }

    fn spec(self) -> Spec {
        match self {
            Self::Python => Spec {
                label: "py",
                files: &["pyproject.toml", "setup.py", "requirements.txt"],
                extensions: &["py"],
                command: &["python", "--version"],
                version_word: 1,
            },
            Self::Node => Spec {
                label: "node",
                files: &["package.json", "package-lock.json", ".nvmrc"],
                extensions: &["js", "ts"],
                command: &["node", "--version"],
                version_word: 0,
            },
            Self::Rust => Spec {
                label: "rust",
                files: &["Cargo.toml", "rust-toolchain.toml"],
                extensions: &["rs"],
                command: &["rustc", "--version"],
                version_word: 1,
            },
            Self::Go => Spec {
                label: "go",
                files: &["go.mod", "go.work"],
                extensions: &["go"],
                command: &["go", "version"],
                version_word: 2,
            },
            Self::Nix => Spec {
                label: "nix",
                files: &["flake.nix", "shell.nix", "default.nix"],
                extensions: &["nix"],
                command: &[],
                version_word: 0,
            },
        }
    }

    fn detect<'a>(self, rt: &Runtime, ctx: &'a Context<'_>) -> Result<Detection<'a>, Outcome> {
        let spec = self.spec();
        let variables: &[&str] = match self {
            Self::Python => &["VIRTUAL_ENV", "CONDA_DEFAULT_ENV"],
            Self::Nix => &["IN_NIX_SHELL"],
            _ => &[],
        };
        if let Some((variable, value)) = variables
            .iter()
            .find_map(|&name| ctx.env(name).map(|value| (name, value)))
            .filter(|(_, value)| !value.is_empty())
        {
            return Ok(Detection {
                spec,
                evidence: Evidence::Environment { variable, value },
                version: Version::NotApplicable,
            });
        }

        let project = rt.directory(ctx).ok_or(Outcome::Pending)?;
        if !spec.files.iter().any(|file| project.files.contains(*file))
            && !spec
                .extensions
                .iter()
                .any(|extension| project.extensions.contains(*extension))
        {
            return Err(Outcome::Hidden("project files did not match"));
        }
        let version = if spec.command.is_empty() {
            Version::NotApplicable
        } else {
            let argv: Vec<_> = spec.command.iter().map(|arg| (*arg).to_owned()).collect();
            match rt.command(ctx, &argv, Duration::from_secs(30), Duration::from_secs(2)) {
                Outcome::Show(output) => Version::Ready(
                    output
                        .split_whitespace()
                        .nth(spec.version_word)
                        .map(str::to_owned),
                ),
                Outcome::Pending => Version::Pending,
                Outcome::Failed(error) => Version::Unavailable(error),
                _ => unreachable!("command probe returns text, pending, or an error"),
            }
        };
        Ok(Detection {
            spec,
            evidence: Evidence::Project(project),
            version,
        })
    }

    pub(super) fn evaluate(self, rt: &Runtime, ctx: &Context<'_>) -> Outcome {
        let detected = match self.detect(rt, ctx) {
            Ok(detected) => detected,
            Err(outcome) => return outcome,
        };
        let label = detected.spec.label;
        if matches!(self, Self::Python)
            && let Evidence::Environment { value, .. } = detected.evidence
        {
            return Outcome::Show(format!("{label}:{}", literal(environment_name(value))));
        }
        match detected.version {
            Version::Pending => Outcome::Pending,
            Version::Unavailable(error) => Outcome::Failed(error),
            Version::Ready(Some(version)) => Outcome::Show(format!("{label}:{version}")),
            Version::Ready(None) | Version::NotApplicable => Outcome::Show(label.into()),
        }
    }

    pub(super) fn info(
        self,
        lua: &Lua,
        rt: &Runtime,
        ctx: &Context<'_>,
    ) -> mlua::Result<(Option<Table>, &'static str)> {
        let detected = match self.detect(rt, ctx) {
            Ok(detected) => detected,
            Err(Outcome::Pending) => return Ok((None, "pending")),
            Err(_) => return Ok((None, "not_detected")),
        };
        let table = lua.create_table()?;
        match detected.evidence {
            Evidence::Environment { variable, value } => {
                table.set("source", "environment")?;
                let environment = lua.create_table_from([
                    ("variable", variable),
                    ("value", value),
                    ("name", environment_name(value)),
                ])?;
                table.set("environment", environment)?;
            }
            Evidence::Project(project) => {
                table.set("source", "project")?;
                table.set(
                    "files",
                    lua.create_sequence_from(
                        detected
                            .spec
                            .files
                            .iter()
                            .copied()
                            .filter(|file| project.files.contains(*file)),
                    )?,
                )?;
                table.set(
                    "extensions",
                    lua.create_sequence_from(
                        detected
                            .spec
                            .extensions
                            .iter()
                            .copied()
                            .filter(|extension| project.extensions.contains(*extension)),
                    )?,
                )?;
            }
        }
        let version_state = match detected.version {
            Version::NotApplicable => "not_applicable",
            Version::Pending => "pending",
            Version::Ready(Some(version)) => {
                table.set("version", version)?;
                "ready"
            }
            Version::Ready(None) => "unrecognized",
            Version::Unavailable(error) => {
                table.set("version_error", error)?;
                "unavailable"
            }
        };
        table.set("version_state", version_state)?;
        Ok((Some(table), "detected"))
    }
}

fn environment_name(value: &str) -> &str {
    Path::new(value)
        .file_name()
        .and_then(|part| part.to_str())
        .unwrap_or(value)
}
