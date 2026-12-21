//! Resolve the history directory before provider discovery. Every durable
//! conversation and all its auxiliary paths share this one chosen root.

use std::path::{Path, PathBuf};

use mentra::runtime::FileRuntimeStore;

use crate::{error::RunError, store};

use super::RuntimeBuilder;

/// The caller can select a directory or volatile history. Leaving the
/// setting absent uses the default Basis directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum History {
    /// [`RuntimeBuilder::with_store_dir`]: kept in this directory.
    Directory(PathBuf),
    /// [`RuntimeBuilder::with_ephemeral_history`]: kept in memory, and
    /// nowhere else.
    Ephemeral,
}

impl History {
    /// Basis owns the storage format. Cargo can enable SQLite through a
    /// sibling dependency without changing which store the SDK reads.
    pub(super) fn open(posture: Option<&Self>) -> Result<Option<FileRuntimeStore>, RunError> {
        match posture {
            Some(Self::Directory(dir)) => store::store_in(dir).map(Some),
            Some(Self::Ephemeral) => Ok(None),
            None => store::store_in(&store::default_directory()).map(Some),
        }
    }
}

impl RuntimeBuilder {
    /// Choose the file store for this runtime. The default directory is
    /// derived from the process working directory. Set this explicitly to
    /// keep independent workspaces in separate roots.
    ///
    /// Building initializes `dir`. The record, working snapshot, transcript
    /// and leaf live in `agents/<id>/`. Rules and run events live beside
    /// `agents/`. Compaction archives and remote conversation references
    /// follow this root. [`crate::store::list_in`] can read it without
    /// starting a runtime or creating files.
    ///
    /// A legacy `runtime.sqlite` from Basis 0.6 causes [`Self::build`] to
    /// return [`RunError::LegacyStore`]. Keep using the old version to read
    /// that history or choose a new directory for new work.
    ///
    /// The last call to this method or [`Self::with_ephemeral_history`]
    /// determines the history backend.
    pub fn with_store_dir(self, dir: impl Into<PathBuf>) -> Self {
        Self {
            history: Some(History::Directory(dir.into())),
            ..self
        }
    }

    /// Keeps this runtime's conversations in memory, and nowhere else.
    ///
    /// The sibling of [`with_store_dir`](Self::with_store_dir), for the caller
    /// whose answer to *where* is *nowhere*. mentra's in-memory store backs it:
    /// nothing is written, no tool output is spilled, no directory is
    /// created, and dropping the [`Runtime`](crate::Runtime) takes the history with it.
    ///
    /// Mentra 0.39 also suppresses compaction archives for volatile stores.
    ///
    /// **Nothing survives the process.** While the runtime lives a conversation
    /// behaves as it always does — [`Workspace::resume`](crate::Workspace::resume)
    /// finds an agent this runtime minted, because the store lives exactly as
    /// long as the runtime does. Past that edge there is nothing to find: a
    /// later process cannot resume one of these by agent id, a second runtime
    /// gets its own empty store, and
    /// [`store::list_in`](crate::store::list_in) has no file to read whichever
    /// directory it is pointed at, so `session/list` over ACP reports nothing.
    /// There is no flush and no export — a host that might want a transcript
    /// later wants [`with_store_dir`](Self::with_store_dir) now.
    ///
    /// Who asks for it. A test suite, which otherwise writes to the real
    /// database under the user's data directory. And a host whose conversations
    /// are genuinely disposable — a request-scoped run inside a server, a
    /// one-shot classifier — where keeping a transcript is a cost and a
    /// disclosure rather than a feature.
    ///
    /// Setting this and [`with_store_dir`](Self::with_store_dir) is not an
    /// error: they write one field, so the last call wins — the same rule as
    /// every single-valued knob on this builder, and what makes the
    /// half-configured builder this type advertises usable.
    pub fn with_ephemeral_history(self) -> Self {
        Self {
            history: Some(History::Ephemeral),
            ..self
        }
    }

    /// The history directory this recipe names, if any — what
    /// [`Workspace::open`](crate::Workspace::open) derives the workspace
    /// memory root beside ([`crate::memory`]), read here because the private
    /// path resolves memory before the runtime exists.
    pub(crate) fn named_store_dir(&self) -> Option<&Path> {
        match &self.history {
            Some(History::Directory(dir)) => Some(dir),
            _ => None,
        }
    }
}
