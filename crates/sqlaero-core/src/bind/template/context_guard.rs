#[derive(Clone, Copy)]
pub(super) struct ContextChange {
    pub(super) start: usize,
    pub(super) setting: &'static str,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ContextStatement {
    First,
    Other,
    Set,
}

/// Observe only statement prefixes and SET assignment targets, never SQL
/// expressions or Python values. This is a binding precondition, not a SQL
/// validator. A possible change remains unconfirmed for this whole request.
pub(super) struct ContextGuard {
    enabled: bool,
    pub(super) statement: ContextStatement,
    default_global: bool,
    target_global: bool,
    at_marks: u8,
    value: bool,
    depth: usize,
    character: bool,
    candidate: Option<ContextChange>,
    pending: Option<ContextChange>,
    pub(super) barrier: Option<ContextChange>,
}

impl ContextGuard {
    pub(super) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            statement: ContextStatement::First,
            default_global: false,
            target_global: false,
            at_marks: 0,
            value: false,
            depth: 0,
            character: false,
            candidate: None,
            pending: None,
            barrier: None,
        }
    }

    pub(super) fn needs_words(&self) -> bool {
        self.enabled
            && self.barrier.is_none()
            && (self.statement == ContextStatement::First
                || (self.statement == ContextStatement::Set && !self.value))
    }

    pub(super) fn word(&mut self, word: &[u8], start: usize) {
        if !self.needs_words() {
            return;
        }
        if self.statement == ContextStatement::First {
            self.statement = if word.eq_ignore_ascii_case(b"SET") {
                ContextStatement::Set
            } else {
                ContextStatement::Other
            };
            let setting = if word.eq_ignore_ascii_case(b"CALL") {
                Some("CALL")
            } else if word.eq_ignore_ascii_case(b"EXECUTE") {
                Some("EXECUTE")
            } else {
                None
            };
            self.pending = setting.map(|setting| ContextChange { start, setting });
            return;
        }
        if self.at_marks == 1 {
            return; // @user variables cannot change the input context.
        }
        if word.eq_ignore_ascii_case(b"GLOBAL")
            || word.eq_ignore_ascii_case(b"PERSIST")
            || word.eq_ignore_ascii_case(b"PERSIST_ONLY")
        {
            self.target_global = true;
            if self.at_marks == 0 {
                self.default_global = true;
            }
        } else if word.eq_ignore_ascii_case(b"SESSION") || word.eq_ignore_ascii_case(b"LOCAL") {
            self.target_global = false;
            if self.at_marks == 0 {
                self.default_global = false;
            }
        } else if !self.target_global {
            if self.at_marks == 0
                && (word.eq_ignore_ascii_case(b"NAMES")
                    || word.eq_ignore_ascii_case(b"CHARSET")
                    || (self.character && word.eq_ignore_ascii_case(b"SET")))
            {
                self.pending.get_or_insert(ContextChange {
                    start,
                    setting: "SET NAMES / CHARACTER SET / CHARSET",
                });
                self.value = true;
            } else {
                self.character = self.at_marks == 0 && word.eq_ignore_ascii_case(b"CHARACTER");
                self.candidate = if !word.is_ascii() {
                    Some(ContextChange {
                        start,
                        setting: "unconfirmed non-ASCII session SET target",
                    })
                } else {
                    [
                        "sql_mode",
                        "character_set_client",
                        "character_set_connection",
                        "collation_connection",
                        "time_zone",
                    ]
                    .into_iter()
                    .find(|name| word.eq_ignore_ascii_case(name.as_bytes()))
                    .map(|setting| ContextChange { start, setting })
                };
            }
        }
    }

    pub(super) fn punctuation(&mut self, symbol: u8) {
        if !self.enabled {
            return;
        }
        if symbol == b';' {
            self.barrier = self.barrier.or(self.pending);
            self.statement = ContextStatement::First;
            self.default_global = false;
            self.reset_target();
        } else if self.statement == ContextStatement::Set {
            match symbol {
                b'@' if !self.value => {
                    if self.at_marks == 0 {
                        // @@ without an explicit qualifier means SESSION,
                        // even after a sticky GLOBAL keyword assignment.
                        self.target_global = false;
                    }
                    self.at_marks = self.at_marks.saturating_add(1);
                }
                b'=' if !self.value => {
                    if self.at_marks != 1 && !self.target_global {
                        self.pending = self.pending.or(self.candidate);
                    }
                    self.value = true;
                }
                b'(' => self.depth = self.depth.saturating_add(1),
                b')' => self.depth = self.depth.saturating_sub(1),
                b',' if self.depth == 0 => self.reset_target(),
                _ => (),
            }
        }
    }

    fn reset_target(&mut self) {
        self.target_global = self.default_global;
        self.at_marks = 0;
        self.value = false;
        self.depth = 0;
        self.character = false;
        self.candidate = None;
    }
}
