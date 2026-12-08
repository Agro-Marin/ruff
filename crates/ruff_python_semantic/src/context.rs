#[derive(Debug, Copy, Clone, is_macro::Is)]
pub enum ExecutionContext {
    Runtime,
    Typing,
}
