use super::{Range, WireError};

/// One affected statement's ordered native slots and original hint location.
pub(super) struct UtcOverride {
    pub(super) slots: Range<usize>,
    pub(super) hint: usize,
}

/// Statement-local facts, never a permanent request-context barrier. Ranges
/// are materialized only for affected statements with actual binding slots.
pub(super) struct UtcHints {
    pub(super) ranges: Vec<UtcOverride>,
    first_slot: usize,
    risk: Option<usize>,
    pub(super) comment: HintUtc,
}
impl UtcHints {
    pub(super) fn new() -> Self {
        Self {
            ranges: Vec::new(),
            first_slot: 0,
            risk: None,
            comment: HintUtc::new(),
        }
    }
    pub(super) fn close_comment(&mut self) {
        self.comment.finish_candidate(false);
        self.risk = self.risk.or(self.comment.risk);
        self.comment = HintUtc::new();
    }
    pub(super) fn finish_statement(&mut self, slots: usize) -> Result<(), WireError> {
        if let Some(hint) = self.risk.take()
            && self.first_slot < slots
        {
            self.ranges.try_reserve(1)?;
            self.ranges.push(UtcOverride {
                slots: self.first_slot..slots,
                hint,
            });
        }
        self.first_slot = slots;
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum HintStage {
    Idle,
    Open,
    Name,
    Equals,
    Value,
}

/// Observe just SET_VAR's name/scalar/closing delimiter in the existing lexer.
/// No SQL AST, timezone evaluation, source copy or per-token allocation lives
/// here. A proven first UTC assignment suppresses duplicates only in this same
/// comment; a different comment has no such applicability proof.
pub(super) struct HintUtc {
    depth: usize,
    stage: HintStage,
    start: usize,
    target: bool,
    known_target: bool,
    utc: bool,
    value_tokens: u8,
    first_utc: bool,
    risk: Option<usize>,
}
impl HintUtc {
    fn new() -> Self {
        Self {
            depth: 0,
            stage: HintStage::Idle,
            start: 0,
            target: false,
            known_target: false,
            utc: false,
            value_tokens: 0,
            first_utc: false,
            risk: None,
        }
    }
    fn finish_candidate(&mut self, closed: bool) {
        if self.target && !self.known_target {
            // The server resolves system names with its own collation. An
            // unknown name must not establish same-target duplicate identity.
            self.risk.get_or_insert(self.start);
        } else if self.target && !self.first_utc {
            if closed
                && matches!(self.stage, HintStage::Value)
                && self.value_tokens == 1
                && self.utc
                && self.depth == 1
            {
                self.first_utc = true;
            } else {
                self.risk.get_or_insert(self.start);
            }
        }
        self.target = false;
    }
    pub(super) fn token(&mut self, symbol: u8, raw: &[u8], start: usize) {
        let depth = self.depth;
        if symbol == b'(' {
            self.depth = self.depth.saturating_add(1);
        }
        if symbol == b')' {
            if depth == 1 {
                self.finish_candidate(true);
                self.stage = HintStage::Idle;
            } else if self.target {
                self.value_tokens = 2;
                self.utc = false;
            }
            self.depth = self.depth.saturating_sub(1);
            return;
        }
        if depth == 0 {
            if matches!(self.stage, HintStage::Open) && symbol == b'(' {
                self.stage = HintStage::Name;
            } else if raw.eq_ignore_ascii_case(b"SET_VAR") {
                self.stage = HintStage::Open;
                self.start = start;
                self.target = false;
                self.known_target = false;
                self.value_tokens = 0;
                self.utc = false;
            } else {
                self.stage = HintStage::Idle;
            }
            return;
        }
        if depth > 1 {
            if self.target {
                self.value_tokens = 2;
                self.utc = false;
            }
            return;
        }
        match self.stage {
            HintStage::Name => {
                let name = if symbol == b'i' && raw.len() >= 2 && matches!(raw[0], b'`' | b'"') {
                    &raw[1..raw.len() - 1]
                } else {
                    raw
                };
                self.known_target = symbol == b'i' && name.eq_ignore_ascii_case(b"time_zone");
                self.target = self.known_target || (symbol == b'i' && !name.is_ascii());
                self.stage = if self.target {
                    HintStage::Equals
                } else {
                    HintStage::Idle
                };
            }
            HintStage::Equals => {
                self.stage = HintStage::Value;
                if symbol != b'=' {
                    self.value_tokens = 2;
                }
            }
            HintStage::Value => {
                self.value_tokens = self.value_tokens.saturating_add(1);
                self.utc = self.value_tokens == 1
                    && matches!(symbol, b'i' | b'x')
                    && raw.len() == 8
                    && matches!(raw[0], b'\'' | b'"' | b'`')
                    && raw[7] == raw[0]
                    && &raw[1..7] == b"+00:00";
            }
            _ => (),
        }
    }
}
