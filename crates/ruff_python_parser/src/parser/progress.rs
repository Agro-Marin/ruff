use crate::parser::Parser;

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct TokenId(u32);

impl TokenId {
    pub(super) fn increment(&mut self) {
        self.0 = self.0.wrapping_add(1);
    }
}

#[derive(Debug, Copy, Clone, Default)]
pub(super) struct ParserProgress(Option<TokenId>);

impl ParserProgress {
    #[inline]
    fn has_progressed(self, p: &Parser) -> bool {
        match self.0 {
            None => true,
            Some(prev_token_id) => prev_token_id != p.current_token_id(),
        }
    }

    #[inline]
    pub(super) fn assert_progressing(&mut self, p: &Parser) {
        assert!(
            self.has_progressed(p),
            "The parser is no longer progressing. Stuck at '{}' {:?}:{:?}",
            p.src_text(p.current_token_range()),
            p.current_token_kind(),
            p.current_token_range(),
        );

        self.0 = Some(p.current_token_id());
    }
}
