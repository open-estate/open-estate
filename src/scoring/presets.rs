//! The ten lifestyle presets (plan v3, section 5.3): starting weights offered to everyone, identical in
//! every language. Weights are percentages over the eleven dimensions in [`Dimension::ALL`] order and
//! each preset sums to 100. They are v0 proposals, to be tuned against real searches.

use super::catalog::{Dimension, Text};
use super::profile::Profile;
use std::collections::BTreeMap;

/// A named set of starting weights.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preset {
    pub key: &'static str,
    pub label: Text,
    pub description: Text,
    /// cost, schools, commute, convenience, homefit, style, hazards, crime, environment, investment, fengshui
    pub weights: [u8; Dimension::COUNT],
}

impl Preset {
    pub fn weight(&self, d: Dimension) -> u8 {
        self.weights[d.index()]
    }

    pub fn weights_map(&self) -> BTreeMap<Dimension, f64> {
        Dimension::ALL
            .iter()
            .map(|d| (*d, f64::from(self.weights[d.index()])))
            .collect()
    }

    /// A profile with this preset's weights and every other field at its default.
    /// Sets `renter_mode: true` automatically for [`RENTER_PRESETS`].
    pub fn to_profile(&self) -> Profile {
        Profile {
            weights: self.weights_map(),
            preset: Some(self.key.to_string()),
            renter_mode: is_renter_preset(self.key),
            ..Profile::default()
        }
    }
}

/// The preset table from the plan, in its order.
pub static PRESETS: [Preset; 10] = [
    Preset {
        key: "balanced",
        label: Text::new("Balanced", "均衡", "Equilibrado"),
        description: Text::new(
            "A bit of everything, with cost and commute first.",
            "各方面兼顾，成本与通勤略优先。",
            "Un poco de todo, con prioridad al costo y al trayecto.",
        ),
        weights: [16, 9, 13, 10, 12, 6, 9, 8, 7, 8, 2],
    },
    Preset {
        key: "education_first",
        label: Text::new("Education-first", "教育优先", "Educación primero"),
        description: Text::new(
            "Assigned public schools carry the most weight.",
            "学区公立学校权重最高。",
            "Las escuelas públicas asignadas pesan más.",
        ),
        weights: [12, 28, 9, 6, 12, 4, 7, 9, 5, 6, 2],
    },
    Preset {
        key: "commute_first",
        label: Text::new("Commute-first", "通勤优先", "Trayecto primero"),
        description: Text::new(
            "Short drives to the places you go matter most.",
            "到常去地点的车程最重要。",
            "Lo más importante son los trayectos cortos a sus lugares.",
        ),
        weights: [14, 4, 28, 14, 9, 5, 6, 6, 5, 7, 2],
    },
    Preset {
        key: "multigenerational",
        label: Text::new("Multigenerational household", "多代同堂", "Hogar multigeneracional"),
        description: Text::new(
            "Room for extended family: space, layout and in-law units.",
            "为大家庭留足空间：面积、格局和附属住宅单元。",
            "Espacio para la familia extendida: tamaño, distribución y unidades adicionales.",
        ),
        weights: [16, 9, 9, 10, 24, 4, 7, 8, 5, 6, 2],
    },
    Preset {
        key: "first_home",
        label: Text::new(
            "First home, budget-focused",
            "首次购房，预算优先",
            "Primera vivienda, enfocada en el presupuesto",
        ),
        description: Text::new(
            "Keeping the monthly cost comfortable comes first.",
            "首先确保每月开支宽裕。",
            "Lo primero es un costo mensual cómodo.",
        ),
        weights: [32, 5, 13, 9, 13, 3, 6, 7, 3, 7, 2],
    },
    Preset {
        key: "investor",
        label: Text::new("Investor", "投资者", "Inversionista"),
        description: Text::new(
            "Appreciation, rental yield and resale come first.",
            "增值、租金回报和转售优先。",
            "Primero la plusvalía, el rendimiento de renta y la reventa.",
        ),
        weights: [15, 7, 5, 7, 7, 3, 10, 7, 5, 32, 2],
    },
    Preset {
        key: "feng_shui",
        label: Text::new("Feng-shui-conscious", "注重风水", "Atento al feng shui"),
        description: Text::new(
            "Feng shui and orientation count alongside the basics.",
            "在基本条件之外，同样看重风水与朝向。",
            "El feng shui y la orientación cuentan junto con lo básico.",
        ),
        weights: [12, 12, 7, 7, 12, 6, 8, 7, 7, 7, 15],
    },
    Preset {
        key: "quiet_healthy",
        label: Text::new("Quiet and healthy", "安静健康", "Tranquilo y saludable"),
        description: Text::new(
            "Clean air, low noise and low natural-hazard exposure come first.",
            "空气清新、噪音低、自然灾害风险低优先。",
            "Primero aire limpio, poco ruido y baja exposición a riesgos naturales.",
        ),
        weights: [10, 5, 7, 8, 10, 4, 18, 10, 22, 4, 2],
    },
    Preset {
        key: "walkable",
        label: Text::new("Walkable lifestyle", "步行生活", "Estilo de vida caminable"),
        description: Text::new(
            "Shops, parks and services within walking distance.",
            "商店、公园和服务设施步行可达。",
            "Tiendas, parques y servicios a poca distancia a pie.",
        ),
        weights: [12, 4, 14, 28, 7, 6, 6, 8, 6, 7, 2],
    },
    Preset {
        key: "design_lover",
        label: Text::new("Design lover", "设计爱好者", "Amante del diseño"),
        description: Text::new(
            "The house's style and character matter a lot.",
            "非常看重房屋的风格与特色。",
            "El estilo y el carácter de la casa importan mucho.",
        ),
        weights: [14, 5, 10, 10, 14, 24, 6, 6, 5, 4, 2],
    },
];

/// Renter-focused presets: all sum to 100, with `Dimension::Investment` weight set to 0.
/// Weights order: cost, schools, commute, convenience, homefit, style, hazards, crime, environment, investment, fengshui.
pub static RENTER_PRESETS: [Preset; 4] = [
    Preset {
        key: "renter_wfh_quiet",
        label: Text::new("WFH & Quiet", "居家办公与安静", "Teletrabajo y tranquilidad"),
        description: Text::new(
            "Quiet surroundings, daily/broadband convenience, comfortable rent and dedicated space.",
            "安静的居住环境、日常与网络便利、合理月租以及舒适的居家办公空间。",
            "Entorno tranquilo, conveniencia diaria y conectividad, renta cómoda y espacio adecuado.",
        ),
        weights: [20, 3, 8, 16, 16, 5, 5, 7, 20, 0, 0],
    },
    Preset {
        key: "renter_commuter",
        label: Text::new("Commuter & Car-Free", "通勤与无车生活", "Traslados y sin auto"),
        description: Text::new(
            "Short commutes, walkable errands and transit access alongside a comfortable rent.",
            "短通勤、步行即可满足日常采购与出行，同时兼顾合理月租。",
            "Trayectos cortos, mandados a pie y fácil acceso junto con una renta cómoda.",
        ),
        weights: [22, 2, 28, 24, 8, 3, 3, 6, 4, 0, 0],
    },
    Preset {
        key: "renter_family_schools",
        label: Text::new("Renting for Schools", "学区租房", "Renta por escuelas"),
        description: Text::new(
            "Assigned public schools, neighborhood safety, family space and comfortable rent.",
            "优先考虑学区公立学校、社区安全、家庭居住空间与合理月租。",
            "Escuelas públicas asignadas, seguridad del vecindario, espacio familiar y renta cómoda.",
        ),
        weights: [18, 30, 8, 6, 16, 2, 5, 11, 4, 0, 0],
    },
    Preset {
        key: "renter_budget",
        label: Text::new("Budget-First Renter", "预算优先租客", "Renta enfocada en presupuesto"),
        description: Text::new(
            "Keeping all-in monthly rent, utilities and fees comfortably within budget comes first.",
            "首先确保含水电与各项杂费在内的每月总租金轻松在预算之内。",
            "Mantener la renta mensual total, servicios y cuotas cómodamente dentro del presupuesto.",
        ),
        weights: [38, 3, 18, 15, 10, 2, 4, 6, 4, 0, 0],
    },
];

/// Returns true if `key` identifies one of [`RENTER_PRESETS`].
pub fn is_renter_preset(key: &str) -> bool {
    RENTER_PRESETS.iter().any(|p| p.key == key)
}

/// Looks up a preset by key across both buyer [`PRESETS`] and [`RENTER_PRESETS`].
pub fn preset(key: &str) -> Option<&'static Preset> {
    PRESETS
        .iter()
        .chain(RENTER_PRESETS.iter())
        .find(|p| p.key == key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_sum_to_100_and_keys_are_unique() {
        let mut keys = std::collections::BTreeSet::new();
        for p in PRESETS.iter() {
            let sum: u32 = p.weights.iter().map(|w| u32::from(*w)).sum();
            assert_eq!(sum, 100, "{}", p.key);
            assert!(keys.insert(p.key), "duplicate preset key {}", p.key);
            let prof = p.to_profile();
            assert!(!prof.renter_mode, "buyer preset {} must not set renter_mode", p.key);
            assert!(prof.validate().is_ok(), "{}", p.key);
        }
        for p in RENTER_PRESETS.iter() {
            let sum: u32 = p.weights.iter().map(|w| u32::from(*w)).sum();
            assert_eq!(sum, 100, "{}", p.key);
            assert_eq!(p.weight(Dimension::Investment), 0, "renter preset {} must have 0 investment", p.key);
            assert!(keys.insert(p.key), "duplicate preset key {}", p.key);
            assert!(is_renter_preset(p.key));
            assert_eq!(preset(p.key), Some(p));
            let prof = p.to_profile();
            assert!(prof.renter_mode, "renter preset {} must set renter_mode", p.key);
            assert!(prof.validate().is_ok(), "{}", p.key);
        }
        assert_eq!(preset("investor").unwrap().weight(Dimension::Investment), 32);
        assert!(!is_renter_preset("balanced"));
    }
}
