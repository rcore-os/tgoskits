use crate::{CommonConfig, LogLevel, RiscvPrivilege, RuntimeOptions};

/// Cross-OS board identity, without OS-specific driver or resource policy.
#[derive(Debug)]
pub struct Board {
    /// Stable board identifier used by presets and build selection.
    pub id: &'static str,
    /// Bare-metal target triple selected for this board.
    pub target: &'static str,
}

/// Defaults selected by an OS's static recipe.
#[derive(Debug, Clone, Copy)]
pub struct CommonDefaults {
    /// Logging threshold used when no higher-priority override is supplied.
    pub log: LogLevel,
    /// Optional CPU capacity override before runtime fallback resolution.
    pub max_cpu_num: Option<usize>,
    /// Runtime overrides resolved against captured environment values.
    pub runtime: RuntimeOptions,
}

impl CommonDefaults {
    /// Common unspecified inputs, without resolving runtime fallback values.
    pub const DEFAULT: Self = Self {
        log: LogLevel::Warn,
        max_cpu_num: None,
        runtime: RuntimeOptions {
            task_stack_size: None,
            scheduler_tick_ms: None,
            nohz_full: None,
            exclusive_cpu_pool: None,
            housekeeping_cpus: None,
        },
    };
}

/// Borrowed compile-time recipe, expanded once per request.
#[derive(Debug, Clone, Copy)]
pub struct CommonPreset {
    /// Board identity selected by this recipe.
    pub board: &'static Board,
    /// Cross-OS defaults applied after expansion.
    pub defaults: CommonDefaults,
    /// Borrowed feature fragments expanded in first-seen order.
    pub feature_sets: &'static [&'static [&'static str]],
    /// Complete rustc arguments retained in order, including duplicates.
    pub rustflags: &'static [&'static str],
    /// Environment entries applied in order, with later duplicate keys winning.
    pub env: &'static [(&'static str, &'static str)],
    /// Explicit RISC-V privilege level for the selected kernel image.
    pub riscv_privilege: Option<RiscvPrivilege>,
    /// Suppress the selected package's default Cargo features.
    pub no_default_features: bool,
}

impl CommonPreset {
    /// Start a recipe with no features, flags or environment entries.
    pub const fn new(board: &'static Board, defaults: CommonDefaults) -> Self {
        Self {
            board,
            defaults,
            feature_sets: &[],
            rustflags: &[],
            env: &[],
            riscv_privilege: None,
            no_default_features: false,
        }
    }

    /// Select the explicit RISC-V privilege level for this recipe.
    pub const fn with_riscv_privilege(mut self, privilege: Option<RiscvPrivilege>) -> Self {
        self.riscv_privilege = privilege;
        self
    }

    /// Suppress the selected package's default Cargo features.
    pub const fn with_no_default_features(mut self) -> Self {
        self.no_default_features = true;
        self
    }

    /// Select borrowed feature fragments in expansion order.
    pub const fn with_feature_sets(mut self, sets: &'static [&'static [&'static str]]) -> Self {
        self.feature_sets = sets;
        self
    }

    /// Select environment entries; later duplicate keys win during expansion.
    pub const fn with_env(mut self, env: &'static [(&'static str, &'static str)]) -> Self {
        self.env = env;
        self
    }

    /// Select complete rustc arguments, retaining order and duplicates.
    pub const fn with_rustflags(mut self, flags: &'static [&'static str]) -> Self {
        self.rustflags = flags;
        self
    }

    /// Expand features in first-seen order, retain all flags, and apply env last-wins.
    pub fn materialize(&self) -> CommonConfig {
        let mut features: Vec<String> = Vec::new();
        for set in self.feature_sets {
            for feature in *set {
                if !features.iter().any(|item| item.as_str() == *feature) {
                    features.push((*feature).to_owned());
                }
            }
        }
        CommonConfig {
            target: Some(self.board.target.to_owned()),
            features,
            no_default_features: self.no_default_features,
            rustflags: self
                .rustflags
                .iter()
                .map(|flag| (*flag).to_owned())
                .collect(),
            env: self
                .env
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
            log: self.defaults.log,
            max_cpu_num: self.defaults.max_cpu_num,
            runtime: self.defaults.runtime,
            riscv_privilege: self.riscv_privilege,
        }
    }
}
