//! The Jingnan RV64 processor family.

pub(crate) struct CpuModel {
    /// Marketing name, for example 房山·什刹海.
    pub(crate) name: &'static str,
    /// Latin name written into the device tree so guest software can show it.
    pub(crate) latin: &'static str,
    pub(crate) cores: u8,
    /// Host translation threads this model is specified for.
    pub(crate) threads: u8,
    pub(crate) isa: &'static str,
    pub(crate) position: &'static str,
}

impl CpuModel {
    pub(crate) fn cores_threads(&self) -> String {
        format!("{}C/{}T", self.cores, self.threads)
    }

    pub(crate) fn label(&self) -> String {
        format!("{} · {}", self.name, self.cores_threads())
    }

    pub(crate) fn detail(&self) -> String {
        format!(
            "{} · {} · {} · {} 宿主线程",
            self.cores_threads(),
            self.isa,
            self.position,
            self.threads
        )
    }
}

pub(crate) const MODELS: [CpuModel; 5] = [
    CpuModel {
        name: "房山·什刹海",
        latin: "Fangshan-Shichahai",
        cores: 4,
        threads: 8,
        isa: "RV64GC",
        position: "旗舰级",
    },
    CpuModel {
        name: "房山·琉璃河",
        latin: "Fangshan-Liulihe",
        cores: 4,
        threads: 4,
        isa: "RV64GC",
        position: "主流级",
    },
    CpuModel {
        name: "房山·韩村河",
        latin: "Fangshan-Hancunhe",
        cores: 2,
        threads: 4,
        isa: "RV64GC",
        position: "中端级",
    },
    CpuModel {
        name: "涿州·郦道元",
        latin: "Zhuozhou-Lidaoyuan",
        cores: 2,
        threads: 2,
        isa: "RV64IMAC",
        position: "经济级",
    },
    CpuModel {
        name: "涿州·东仙坡",
        latin: "Zhuozhou-Dongxianpo",
        cores: 1,
        threads: 1,
        isa: "RV64I",
        position: "入门级",
    },
];

pub(crate) const DEFAULT_MODEL: usize = 0;

/// Resolve a model by index, Chinese name, Latin name, or case-insensitive prefix.
pub(crate) fn find(spec: &str) -> Option<usize> {
    if let Ok(index) = spec.parse::<usize>() {
        return (index < MODELS.len()).then_some(index);
    }
    let lower = spec.to_ascii_lowercase();
    MODELS.iter().position(|model| {
        model.name == spec
            || model.latin.eq_ignore_ascii_case(spec)
            || model.latin.to_ascii_lowercase().starts_with(&lower)
    })
}
