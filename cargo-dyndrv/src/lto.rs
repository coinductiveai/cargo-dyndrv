//! Which LTO flags each unit gets, ported from cargo's `src/compiler/lto.rs`.
//!
//! A unit's flags depend on the units that link it, so this walks the graph
//! from its roots, as cargo does.

use crate::unit_graph::{Unit, UnitGraph};

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Lto<'a> {
    /// Perform LTO here, with an optional named setting such as `thin`.
    Run(Option<&'a str>),
    /// LTO explicitly disabled.
    Off,
    /// Only bitcode is needed: every user of this unit runs LTO.
    OnlyBitcode,
    /// Both, rustc's default.
    ObjectAndBitcode,
    /// Only object code: nothing downstream runs LTO.
    OnlyObject,
}

impl Lto<'_> {
    pub fn rustc_args(self) -> Vec<String> {
        let codegen = |arg: &str| ["-C".to_owned(), arg.to_owned()];
        match self {
            Lto::Run(None) => codegen("lto").into(),
            Lto::Run(Some(name)) => codegen(&format!("lto={name}")).into(),
            Lto::Off => [codegen("lto=off"), codegen("embed-bitcode=no")].concat(),
            Lto::ObjectAndBitcode => Vec::new(),
            Lto::OnlyBitcode => codegen("linker-plugin-lto").into(),
            Lto::OnlyObject => codegen("embed-bitcode=no").into(),
        }
    }
}

/// The profile's `lto` setting, as cargo's `profiles::Lto`.
enum ProfileLto<'a> {
    Off,
    Bool(bool),
    Named(&'a str),
}

fn profile_lto(unit: &Unit) -> ProfileLto<'_> {
    match unit.profile.lto.as_str() {
        "off" => ProfileLto::Off,
        "true" => ProfileLto::Bool(true),
        "false" => ProfileLto::Bool(false),
        name => ProfileLto::Named(name),
    }
}

fn can_lto(crate_type: &str) -> bool {
    matches!(crate_type, "bin" | "staticlib" | "cdylib")
}

fn is_dynamic(crate_type: &str) -> bool {
    matches!(crate_type, "dylib" | "cdylib" | "proc-macro")
}

fn needs_object(crate_types: &[&str]) -> bool {
    crate_types
        .iter()
        .any(|crate_type| can_lto(crate_type) || is_dynamic(crate_type))
}

fn lto_when_needs_object<'a>(crate_types: &[&str]) -> Lto<'a> {
    if crate_types.iter().all(|crate_type| *crate_type == "dylib") {
        Lto::OnlyObject
    } else {
        Lto::ObjectAndBitcode
    }
}

/// The LTO setting of every unit, indexed like `graph.units`.
pub fn generate(graph: &UnitGraph) -> Vec<Lto<'_>> {
    let mut map: Vec<Option<Lto<'_>>> = vec![None; graph.units.len()];
    for &root in &graph.roots {
        let unit = &graph.units[root];
        let root_lto = match profile_lto(unit) {
            ProfileLto::Bool(false) => Lto::OnlyObject,
            ProfileLto::Off => Lto::Off,
            _ => {
                let crate_types = unit.crate_types();
                if unit.target.for_host() {
                    Lto::OnlyObject
                } else if needs_object(&crate_types) {
                    lto_when_needs_object(&crate_types)
                } else {
                    Lto::OnlyBitcode
                }
            }
        };
        calculate(graph, &mut map, root, root_lto);
    }
    // Every unit is reachable from a root, so every unit has a setting.
    map.into_iter()
        .map(|lto| lto.unwrap_or(Lto::ObjectAndBitcode))
        .collect()
}

fn calculate<'a>(
    graph: &'a UnitGraph,
    map: &mut [Option<Lto<'a>>],
    index: usize,
    parent_lto: Lto<'a>,
) {
    let unit = &graph.units[index];
    let crate_types = unit.crate_types();
    let all_lto_types = crate_types.iter().all(|crate_type| can_lto(crate_type));
    let lto = if unit.target.for_host() {
        Lto::OnlyObject
    } else if all_lto_types {
        match profile_lto(unit) {
            ProfileLto::Named(name) => Lto::Run(Some(name)),
            ProfileLto::Off => Lto::Off,
            ProfileLto::Bool(true) => Lto::Run(None),
            ProfileLto::Bool(false) => Lto::OnlyObject,
        }
    } else {
        match (parent_lto, needs_object(&crate_types)) {
            (Lto::Run(_), false) => Lto::OnlyBitcode,
            (Lto::Run(_), true) | (Lto::OnlyBitcode, true) => lto_when_needs_object(&crate_types),
            (Lto::Off, _) => Lto::Off,
            (_, false) | (Lto::OnlyObject, true) | (Lto::ObjectAndBitcode, true) => parent_lto,
        }
    };

    let merged = match map[index] {
        None => lto,
        Some(previous) => {
            let merged = match (lto, previous) {
                (Lto::OnlyBitcode, Lto::OnlyBitcode) => Lto::OnlyBitcode,
                (Lto::OnlyObject, Lto::OnlyObject) => Lto::OnlyObject,
                (Lto::Run(s), _) | (_, Lto::Run(s)) => Lto::Run(s),
                (Lto::Off, _) | (_, Lto::Off) => Lto::Off,
                (Lto::ObjectAndBitcode, _) | (_, Lto::ObjectAndBitcode) => Lto::ObjectAndBitcode,
                (Lto::OnlyObject, Lto::OnlyBitcode) | (Lto::OnlyBitcode, Lto::OnlyObject) => {
                    Lto::ObjectAndBitcode
                }
            };
            if merged == previous {
                return;
            }
            merged
        }
    };
    map[index] = Some(merged);

    for dep in &unit.dependencies {
        calculate(graph, map, dep.index, merged);
    }
}
