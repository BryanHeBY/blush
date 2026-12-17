//! Parses Git's NUL-delimited porcelain output without interpreting path bytes.

use std::{sync::Arc, time::Duration};

use super::{Context, QueryResult, Runtime, modules::Outcome};

#[derive(Default)]
pub(super) struct GitStatus<'a> {
    pub branch: &'a str,
    pub staged: usize,
    pub modified: usize,
    pub untracked: usize,
    pub conflicts: usize,
    pub ahead: usize,
    pub behind: usize,
}

pub(super) const ARGS: &[&str] = &[
    "--no-optional-locks",
    "status",
    "--porcelain=v2",
    "--branch",
    "-z",
    "--untracked-files=normal",
];

pub(super) fn query(rt: &Runtime, ctx: &Context<'_>) -> Result<Arc<QueryResult>, Outcome> {
    let argv = std::iter::once("git")
        .chain(ARGS.iter().copied())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    match rt.query(
        ctx,
        &argv,
        Duration::from_secs(2),
        Duration::from_secs(2),
        true,
    ) {
        Ok(Some(result)) => Ok(result),
        Ok(None) => Err(Outcome::Pending),
        Err(error) => Err(Outcome::Failed(error.to_string())),
    }
}

pub(super) fn status(result: &QueryResult) -> Result<GitStatus<'_>, Outcome> {
    match result {
        Ok(output) if output.status.success() => {
            parse(&output.stdout).ok_or(Outcome::Hidden("Git branch unavailable"))
        }
        Ok(_) => Err(Outcome::Hidden("Git status unavailable in this directory")),
        Err(error) => Err(Outcome::Failed(error.to_string())),
    }
}

pub(super) fn parse(bytes: &[u8]) -> Option<GitStatus<'_>> {
    let mut result = GitStatus::default();
    let mut oid = "";
    let mut fields = bytes.split(|byte| *byte == 0);
    while let Some(record) = fields.next() {
        if let Some(branch) = record.strip_prefix(b"# branch.head ") {
            result.branch = std::str::from_utf8(branch).unwrap_or("");
        } else if let Some(value) = record.strip_prefix(b"# branch.oid ") {
            oid = std::str::from_utf8(value).unwrap_or("");
        } else if let Some(value) = record.strip_prefix(b"# branch.ab ") {
            if let Ok(counts) = std::str::from_utf8(value)
                && let Some((ahead, behind)) = counts.split_once(' ')
            {
                result.ahead = ahead.trim_start_matches('+').parse().unwrap_or_default();
                result.behind = behind.trim_start_matches('-').parse().unwrap_or_default();
            }
        } else {
            match record {
                [kind @ (b'1' | b'2'), b' ', staged, modified, ..] => {
                    result.staged += usize::from(*staged != b'.');
                    result.modified += usize::from(*modified != b'.');
                    // A rename's source path is a separate record.
                    if *kind == b'2' {
                        fields.next();
                    }
                }
                [b'u', b' ', ..] => result.conflicts += 1,
                [b'?', b' ', ..] => result.untracked += 1,
                _ => {}
            }
        }
    }
    if result.branch == "(detached)" && !oid.is_empty() {
        result.branch = oid.get(..7).unwrap_or(oid);
    }
    (!result.branch.is_empty()).then_some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_branch_and_counts_changes_with_odd_rename_paths() {
        let git = parse(b"# branch.head work\0# branch.ab +2 -3\x002 R. renamed\0? source-with-newline\nname\x001 .M file\0? another\0u UU conflict\0")
            .expect("Git branch");
        assert_eq!(git.branch, "work");
        assert_eq!((git.ahead, git.behind), (2, 3));
        assert_eq!(
            (git.staged, git.modified, git.untracked, git.conflicts),
            (1, 1, 1, 1)
        );
    }
}
