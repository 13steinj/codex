//! Routing for independently installed source distributions.

#[cfg(any(not(debug_assertions), test))]
use std::ffi::OsStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceUpdateKind {
    Cli,
    Desktop,
}

impl SourceUpdateKind {
    #[cfg(any(not(debug_assertions), test))]
    pub(crate) fn from_environment(command: Option<&OsStr>, kind: Option<&OsStr>) -> Option<Self> {
        command?;
        Some(if kind == Some(OsStr::new("desktop")) {
            Self::Desktop
        } else {
            Self::Cli
        })
    }

    pub(crate) fn command_args(self) -> (&'static str, &'static [&'static str]) {
        match self {
            Self::Cli => ("codex-source-update", &["cli"]),
            Self::Desktop => ("codex-source-update", &["desktop"]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_marker_is_required_even_with_desktop_kind() {
        for kind in [None, Some(OsStr::new("cli")), Some(OsStr::new("desktop"))] {
            assert_eq!(SourceUpdateKind::from_environment(None, kind), None);
        }
    }

    #[test]
    fn distributions_use_independent_updater_arguments() {
        for (kind, expected) in [("cli", "cli"), ("desktop", "desktop")] {
            let action = SourceUpdateKind::from_environment(
                Some(OsStr::new("codex-source-update")),
                Some(OsStr::new(kind)),
            )
            .unwrap();
            assert_eq!(
                action.command_args(),
                ("codex-source-update", &[expected][..])
            );
        }
    }

    #[test]
    fn absent_or_unknown_kind_defaults_to_cli() {
        for kind in [None, Some(OsStr::new("")), Some(OsStr::new("unknown"))] {
            assert_eq!(
                SourceUpdateKind::from_environment(Some(OsStr::new("")), kind),
                Some(SourceUpdateKind::Cli),
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_unicode_environment_still_routes_to_cli() {
        use std::os::unix::ffi::OsStrExt;

        let invalid = OsStr::from_bytes(b"\xff");
        assert_eq!(
            SourceUpdateKind::from_environment(Some(invalid), Some(invalid)),
            Some(SourceUpdateKind::Cli),
        );
    }
}
