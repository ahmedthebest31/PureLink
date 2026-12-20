//! The engine state behind one lock, and the snapshot a cleaning run reads from
//! it.

use crate::clean::Folded;
use crate::config::{Config, FileSignature};
use crate::rules::{bundled_rules, RuleConfig};
use std::sync::Arc;

/// Mutable state guarded by one reader-writer lock, mirroring the Go `App` mutex.
pub(crate) struct State {
    pub(crate) config: Config,
    /// The rule set exactly as it was loaded or downloaded.
    pub(crate) rules: RuleConfig,
    /// The same set, folded and merged with the user's own names, ready for
    /// matching.
    pub(crate) folded: Arc<Folded>,
    /// What the settings file looked like when it was last read or written, so
    /// a hand edit can be noticed without parsing the file on every poll.
    pub(crate) config_signature: Option<FileSignature>,
    /// The same for `rules.json`: `purelink rules update` beside a running daemon
    /// has to take effect without a restart.
    pub(crate) rules_signature: Option<FileSignature>,
    /// A hash of the rule file's bytes as they were last read.
    ///
    /// The signature is size and modification time, and an edit that keeps the size
    /// and puts the old time back - `cp -p`, `tar x`, `rsync -t`, a restored backup,
    /// a container layer - is invisible to it.
    pub(crate) rules_hash: Option<u64>,
    /// Whether the rules in force are the ones compiled into this build.
    ///
    /// The runtime path falls back to them only when they are already what is in
    /// force: a list that is working is never replaced by the bundled one because a
    /// file happened to be unreadable at that moment.
    pub(crate) rules_are_bundled: bool,
}

impl State {
    /// A fresh state: the default settings and the rules compiled into this
    /// build.
    pub(crate) fn new(config: Config) -> Self {
        let mut state = Self {
            config,
            rules: RuleConfig::default(),
            folded: Arc::new(Folded {
                blocklist: Vec::new(),
                prefixes: Vec::new(),
            }),
            config_signature: None,
            rules_signature: None,
            rules_hash: None,
            rules_are_bundled: true,
        };
        state.install(bundled_rules());
        state
    }

    /// Make `rules` the active rule set. Every path that loads, downloads or
    /// falls back to a rule set goes through here, so the raw set and the folded
    /// one can never disagree about which set is in force.
    pub(crate) fn install(&mut self, rules: RuleConfig) {
        self.rules = rules;
        self.refold();
    }

    /// Rebuild the folded rule set from the rules in force and the user's own
    /// extra names.
    ///
    /// Only called when one of those changes: a rule set is installed, a config
    /// file is read, or a setting is written. Never on a read.
    pub(crate) fn refold(&mut self) {
        let fold = |extra: &[String], base: &[String]| -> Vec<String> {
            base.iter()
                .chain(extra.iter())
                .map(|name| name.to_lowercase())
                .collect()
        };
        self.folded = Arc::new(Folded {
            blocklist: fold(&self.config.extra_blocklist, &self.rules.blocklist),
            prefixes: fold(&self.config.extra_prefixes, &self.rules.prefixes),
        });
    }
}

/// Immutable snapshot of everything [`Engine::clean`](crate::Engine::clean) needs
/// from the state.
pub(crate) struct Snapshot {
    pub(crate) enable_clipboard_commands: bool,
    pub(crate) wsl_mode: bool,
    pub(crate) unshorten: bool,
    pub(crate) cloud_boost: bool,
    pub(crate) youtube_shorts: bool,
    pub(crate) ignore_list: Vec<String>,
    /// Shared with the state rather than rebuilt: the folded set only changes
    /// when the rules or the user's extra names do.
    pub(crate) rules: Arc<Folded>,
}
