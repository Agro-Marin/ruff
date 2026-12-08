#[derive(Debug, Clone)]
pub struct StarImport<'a> {
    pub level: u32,
    pub module: Option<&'a str>,
}
