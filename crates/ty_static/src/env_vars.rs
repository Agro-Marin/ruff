use ruff_macros::attribute_env_vars_metadata;

pub struct EnvVars;

#[attribute_env_vars_metadata]
impl EnvVars {
    pub const TY_LOG: &'static str = "TY_LOG";

    pub const TY_LOG_PROFILE: &'static str = "TY_LOG_PROFILE";

    #[attr_hidden]
    pub const TY_MEMORY_REPORT: &'static str = "TY_MEMORY_REPORT";

    #[attr_hidden]
    pub const TY_CONSTRAINT_SET_ORDER: &'static str = "TY_CONSTRAINT_SET_ORDER";

    pub const TY_MAX_PARALLELISM: &'static str = "TY_MAX_PARALLELISM";

    pub const TY_CONFIG_FILE: &'static str = "TY_CONFIG_FILE";

    pub const TY_OUTPUT_FORMAT: &'static str = "TY_OUTPUT_FORMAT";

    pub const TY_UV: &'static str = "TY_UV";

    #[attr_hidden]
    pub const UV: &'static str = "UV";

    pub const VIRTUAL_ENV: &'static str = "VIRTUAL_ENV";

    pub const PYTHONPATH: &'static str = "PYTHONPATH";

    pub const CONDA_DEFAULT_ENV: &'static str = "CONDA_DEFAULT_ENV";

    pub const CONDA_PREFIX: &'static str = "CONDA_PREFIX";

    pub const CONDA_ROOT: &'static str = "_CONDA_ROOT";


    pub const CLICOLOR: &'static str = "CLICOLOR";

    pub const CLICOLOR_FORCE: &'static str = "CLICOLOR_FORCE";

    pub const FORCE_COLOR: &'static str = "FORCE_COLOR";

    pub const NO_COLOR: &'static str = "NO_COLOR";

    pub const TERM: &'static str = "TERM";

    pub const RAYON_NUM_THREADS: &'static str = "RAYON_NUM_THREADS";

    pub const XDG_CONFIG_HOME: &'static str = "XDG_CONFIG_HOME";
}
