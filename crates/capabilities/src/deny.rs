use crate::{
    AI_MODELS, ALLOWED_OUTBOUND_HOSTS, CAPABILITY_SETS, ENVIRONMENT, FILES, InheritConfiguration,
    KEY_VALUE_STORES, SQLITE_DATABASES, VARIABLES,
};
use std::collections::HashMap;
use wac_graph::types::{ItemKind, SubtypeChecker, are_semver_compatible};
use wac_graph::{CompositionGraph, types::Package};
use wasmparser::{Parser, Payload};

const SPIN_DENY_ADAPTER_BYTES: &[u8] = include_bytes!("../deny_adapter.wasm");

/// Composes a deny adapter into a Wasm component to block host capabilities that
/// are not explicitly inherited.
///
/// Given the raw bytes of a Wasm component (`source`) and an [`InheritConfiguration`]
/// describing which capability sets should remain accessible, this function uses
/// `wac-graph` to wire a bundled deny-all adapter into the component's imports.
/// Imports of any version of an interface in an inherited capability set are left
/// untouched so the host can satisfy them at runtime. All other matching imports are
/// fulfilled by the deny adapter, which refuses every call (typically with an
/// access-denied error).
///
/// Fails closed: an import of a capability interface that is neither inherited nor
/// pluggable by the deny adapter (e.g. an unsupported version) is an error.
///
/// Imports are matched on the interface they implement, so a named import such as
/// `primary (implements spin:key-value/key-value@3.0.0)` is treated the same as a
/// plain import of that interface; the label itself is irrelevant.
///
/// If the deny adapter has no exports that match the component's imports (i.e. no
/// plugging is needed), the original `source` bytes are returned unchanged.
pub fn apply_deny_adapter(
    source: &[u8],
    inherits: InheritConfiguration,
) -> anyhow::Result<Vec<u8>> {
    let allow = allow_list(inherits);

    let mut graph = CompositionGraph::new();

    let dependency_package = Package::from_bytes("dependency", None, source, graph.types_mut())?;

    let dependency_id = graph.register_package(dependency_package)?;

    let deny_adapter_package = Package::from_bytes(
        "spin-deny-all-adapter",
        None,
        SPIN_DENY_ADAPTER_BYTES,
        graph.types_mut(),
    )?;

    let deny_adapter_id = graph.register_package(deny_adapter_package)?;

    // Selective plug: wire up only imports NOT in the allow list.
    let socket_instantiation = graph.instantiate(dependency_id);

    let types = graph.types();
    let adapter_exports = &types[graph[deny_adapter_id].ty()].exports;

    let own_interfaces = import_interfaces(source)?;

    let mut plug_exports: Vec<(String, String)> = Vec::new();
    let mut cache = Default::default();
    let mut checker = SubtypeChecker::new(&mut cache);
    for (import_name, socket_ty) in &types[graph[dependency_id].ty()].imports {
        let ItemKind::Instance(iface) = socket_ty else {
            continue;
        };

        // Named imports resolve to the interface they implement; plain imports to their own name.
        let Some(own_name) = own_interfaces.get(import_name) else {
            anyhow::bail!("import `{import_name}` not found in component import section");
        };
        // wac caches one interface per instance type, named after the first import that
        // used it, so `id` may name a different import that shares this one's type. When
        // encoding, wac merges imports by that id, so it must be denied as well.
        let wac_name = types[*iface].id.as_deref().unwrap_or(import_name);

        let mut denied = vec![own_name.as_str()];
        if wac_name != own_name {
            denied.push(wac_name);
        }
        // Skip interfaces that should be allowed (inherited from host).
        denied.retain(|name| {
            !allow
                .iter()
                .any(|allowed| unversioned(allowed) == unversioned(name))
        });
        if denied.is_empty() {
            continue;
        }

        let plug = denied.iter().find_map(|iface_name| {
            adapter_exports
                .get(*iface_name)
                .map(|ty| (*iface_name, ty))
                .or_else(|| {
                    adapter_exports
                        .iter()
                        .find(|(export_name, _)| are_semver_compatible(export_name, iface_name))
                        .map(|(export_name, ty)| (export_name.as_str(), ty))
                })
                .filter(|(_, plug_ty)| {
                    checker
                        .is_subtype(**plug_ty, types, *socket_ty, types)
                        .is_ok()
                })
        });

        if let Some((plug_name, _)) = plug {
            plug_exports.push((plug_name.to_owned(), import_name.clone()));
        } else if let Some((iface_name, set)) = denied.iter().find_map(|iface_name| {
            capability_set(unversioned(iface_name)).map(|set| (*iface_name, set))
        }) {
            // Left unplugged, the host would satisfy this import and bypass isolation.
            anyhow::bail!(
                "import `{import_name}` (`{iface_name}`) requires the `{set}` capability, \
                 which is not inherited, and this interface version cannot be denied; \
                 inherit `{set}` or use a supported version of the interface"
            );
        }
    }

    if plug_exports.is_empty() {
        // No plugging needed — return the original source as-is.
        return Ok(source.to_vec());
    }

    let plug_instantiation = graph.instantiate(deny_adapter_id);
    for (plug_name, socket_name) in plug_exports {
        let export = graph.alias_instance_export(plug_instantiation, &plug_name)?;
        graph.set_instantiation_argument(socket_instantiation, &socket_name, export)?;
    }

    // Export all exports from the socket (dependency) component.
    for name in graph.types()[graph[dependency_id].ty()]
        .exports
        .keys()
        .cloned()
        .collect::<Vec<_>>()
    {
        let export = graph.alias_instance_export(socket_instantiation, &name)?;
        graph.export(export, &name)?;
    }

    let bytes = graph.encode(Default::default())?;
    Ok(bytes)
}

/// Maps each top-level import name to the interface it imports: its `implements`
/// value for a named import, otherwise the import name itself.
fn import_interfaces(source: &[u8]) -> anyhow::Result<HashMap<String, String>> {
    let mut interfaces = HashMap::new();
    let mut depth: u32 = 0;
    for payload in Parser::new(0).parse_all(source) {
        match payload? {
            Payload::ModuleSection { .. } | Payload::ComponentSection { .. } => depth += 1,
            Payload::End(_) if depth > 0 => depth -= 1,
            Payload::ComponentImportSection(reader) if depth == 0 => {
                for import in reader {
                    let name = import?.name;
                    interfaces.insert(
                        name.name.to_owned(),
                        name.implements.unwrap_or(name.name).to_owned(),
                    );
                }
            }
            _ => {}
        }
    }
    Ok(interfaces)
}

fn unversioned(name: &str) -> &str {
    name.split_once('@').map_or(name, |(base, _)| base)
}

fn capability_set(iface_base: &str) -> Option<&'static str> {
    CAPABILITY_SETS
        .iter()
        .find(|(_, ifaces)| ifaces.iter().any(|i| unversioned(i) == iface_base))
        .map(|(set, _)| *set)
}

fn allow_list(inherits: InheritConfiguration) -> Vec<&'static str> {
    let mut allow = vec![];

    match inherits {
        InheritConfiguration::All => {
            for (_, capability_set) in CAPABILITY_SETS {
                allow.extend_from_slice(capability_set);
            }
        }
        InheritConfiguration::Some(inherits) => {
            for config in inherits {
                match config.as_str() {
                    "ai_models" => allow.extend_from_slice(AI_MODELS),
                    "allowed_outbound_hosts" => allow.extend_from_slice(ALLOWED_OUTBOUND_HOSTS),
                    "environment" => allow.extend_from_slice(ENVIRONMENT),
                    "files" => allow.extend_from_slice(FILES),
                    "key_value_stores" => allow.extend_from_slice(KEY_VALUE_STORES),
                    "sqlite_databases" => allow.extend_from_slice(SQLITE_DATABASES),
                    "variables" => allow.extend_from_slice(VARIABLES),
                    _ => {}
                }
            }
        }
        InheritConfiguration::None => {}
    }

    allow
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use wac_graph::types::Types;

    const KV: &str = "spin:key-value/key-value@3.0.0";
    const ENV: &str = "wasi:cli/environment@0.2.6";
    // Versions that real toolchains emit on the tracks the capability lists pin:
    // Rust's `wasm32-wasip2` target imports WASI 0.2.9 where the lists carry 0.2.6,
    // and spin-sdk 5.2.0 imports `spin:postgres/postgres@4.0.0` where the list
    // carries 4.2.0.
    const ENV_NEWER: &str = "wasi:cli/environment@0.2.9";
    const SDK_PG4: &str = "spin:postgres/postgres@4.0.0";

    // Imports use an empty instance type, which any adapter export trivially satisfies.
    fn component(imports: &[(&str, Option<&str>)]) -> Vec<u8> {
        let mut wat = String::from("(component\n");
        for (name, implements) in imports {
            match implements {
                Some(iface) => wat.push_str(&format!(
                    "  (import \"{name}\" (implements \"{iface}\") (instance))\n"
                )),
                None => wat.push_str(&format!("  (import \"{name}\" (instance))\n")),
            }
        }
        wat.push(')');
        wat::parse_str(&wat).expect("valid WAT")
    }

    // The composed component also carries the deny adapter's own imports (wasi:io etc.),
    // so tests check for specific names rather than an empty import set.
    fn remaining_imports(bytes: &[u8]) -> Vec<String> {
        let mut types = Types::default();
        let package = Package::from_bytes("out", None, bytes, &mut types).expect("valid component");
        types[package.ty()].imports.keys().cloned().collect()
    }

    fn assert_denied(bytes: &[u8], names: &[&str]) {
        let remaining = remaining_imports(bytes);
        for name in names {
            assert!(
                !remaining.iter().any(|r| r == name),
                "`{name}` should have been denied"
            );
        }
    }

    fn assert_retained(bytes: &[u8], names: &[&str]) {
        let remaining = remaining_imports(bytes);
        for name in names {
            assert!(
                remaining.iter().any(|r| r == name),
                "`{name}` should have been retained"
            );
        }
    }

    fn some(sets: &[&str]) -> InheritConfiguration {
        InheritConfiguration::Some(sets.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn plain_import_is_denied() {
        let source = component(&[(KV, None)]);
        let out = apply_deny_adapter(&source, InheritConfiguration::None).unwrap();
        assert_denied(&out, &[KV]);
    }

    #[test]
    fn named_import_is_denied() {
        let source = component(&[("primary", Some(KV))]);
        let out = apply_deny_adapter(&source, InheritConfiguration::None).unwrap();
        assert_denied(&out, &["primary"]);
    }

    #[test]
    fn named_import_is_allowed_when_inherited() {
        let source = component(&[("primary", Some(KV))]);
        let out = apply_deny_adapter(&source, some(&["key_value_stores"])).unwrap();
        assert_eq!(out, source);
    }

    #[test]
    fn multiple_labels_of_same_interface_are_all_denied() {
        let source = component(&[("primary", Some(KV)), ("backup", Some(KV))]);
        let out = apply_deny_adapter(&source, InheritConfiguration::None).unwrap();
        assert_denied(&out, &["primary", "backup"]);
    }

    #[test]
    fn mixed_named_imports_are_filtered_by_interface() {
        let source = component(&[("primary", Some(KV)), ("env", Some(ENV))]);
        let out = apply_deny_adapter(&source, some(&["key_value_stores"])).unwrap();
        assert_retained(&out, &["primary"]);
        assert_denied(&out, &["env"]);
    }

    #[test]
    fn plain_and_named_imports_of_same_interface_are_both_denied() {
        let source = component(&[(KV, None), ("secondary", Some(KV))]);
        let out = apply_deny_adapter(&source, InheritConfiguration::None).unwrap();
        assert_denied(&out, &[KV, "secondary"]);
    }

    #[test]
    fn unknown_interface_is_left_untouched() {
        let source = component(&[("thing", Some("example:unknown/iface@1.0.0"))]);
        let out = apply_deny_adapter(&source, InheritConfiguration::None).unwrap();
        assert_eq!(out, source);
    }

    // Such an import rewires the export's resources to the host's, breaking composition.
    #[test]
    fn adapter_does_not_import_what_it_exports() {
        let mut types = Types::default();
        let package = Package::from_bytes("adapter", None, SPIN_DENY_ADAPTER_BYTES, &mut types)
            .expect("valid deny adapter");
        let world = &types[package.ty()];
        let conflicts: Vec<_> = world
            .imports
            .keys()
            .filter(|import| {
                world
                    .exports
                    .keys()
                    .any(|export| are_semver_compatible(import, export))
            })
            .collect();
        assert!(
            conflicts.is_empty(),
            "deny adapter imports interfaces it also exports: {conflicts:?}"
        );
    }

    // Anything else is a capability the adapter could reach, e.g. std's WASI imports.
    #[test]
    fn adapter_imports_only_types_used_by_its_exports() {
        let mut types = Types::default();
        let package = Package::from_bytes("adapter", None, SPIN_DENY_ADAPTER_BYTES, &mut types)
            .expect("valid deny adapter");
        let world = &types[package.ty()];

        let mut used = HashSet::new();
        let mut pending: Vec<_> = world
            .exports
            .values()
            .filter_map(|kind| match kind {
                ItemKind::Instance(id) => Some(*id),
                _ => None,
            })
            .collect();
        while let Some(id) = pending.pop() {
            for used_type in types[id].uses.values() {
                if let Some(name) = &types[used_type.interface].id
                    && used.insert(name.as_str())
                {
                    pending.push(used_type.interface);
                }
            }
        }

        let unused: Vec<_> = world
            .imports
            .keys()
            .filter(|import| !used.contains(import.as_str()))
            .collect();
        assert!(
            unused.is_empty(),
            "deny adapter imports interfaces its exports don't use: {unused:?}"
        );
    }

    #[test]
    fn inherit_all_is_passthrough() {
        let source = component(&[(KV, None), ("primary", Some(KV)), ("env", Some(ENV))]);
        let out = apply_deny_adapter(&source, InheritConfiguration::All).unwrap();
        assert_eq!(out, source);
    }

    // Inheritance must match by semver track, exactly as the deny side already does.
    #[test]
    fn plain_import_at_compatible_version_is_allowed_when_inherited() {
        let source = component(&[(SDK_PG4, None)]);
        let out = apply_deny_adapter(&source, some(&["allowed_outbound_hosts"])).unwrap();
        assert_eq!(out, source);
    }

    #[test]
    fn named_import_at_compatible_version_is_allowed_when_inherited() {
        let source = component(&[("env", Some(ENV_NEWER))]);
        let out = apply_deny_adapter(&source, some(&["environment"])).unwrap();
        assert_eq!(out, source);
    }

    // Semver matching is per interface: an inherited set must not admit a
    // compatible version of an interface that belongs to another set.
    #[test]
    fn compatible_version_from_another_set_is_still_denied() {
        let source = component(&[("env", Some(ENV_NEWER))]);
        let out = apply_deny_adapter(&source, some(&["key_value_stores"])).unwrap();
        assert_denied(&out, &["env"]);
    }

    // The host links these, so leaving them unplugged would bypass isolation.
    #[test]
    fn p3_socket_types_are_denied() {
        for iface in [
            "wasi:sockets/types@0.3.0",
            "wasi:sockets/types@0.3.0-rc-2026-03-15",
        ] {
            let source = component(&[(iface, None)]);
            let out = apply_deny_adapter(&source, InheritConfiguration::None).unwrap();
            assert_denied(&out, &[iface]);
        }
    }

    #[test]
    fn p3_socket_types_are_allowed_when_inherited() {
        let source = component(&[("wasi:sockets/types@0.3.0", None)]);
        let out = apply_deny_adapter(&source, some(&["allowed_outbound_hosts"])).unwrap();
        assert_eq!(out, source);
    }

    #[test]
    fn unpluggable_capability_version_fails_closed() {
        for iface in [
            "wasi:http/outgoing-handler@0.2.0-rc-2023-10-18",
            "wasi:sockets/tcp@0.2.0-rc-2023-11-10",
            "wasi:cli/environment@0.2.0-rc-2023-11-10",
            "wasi:filesystem/preopens@0.2.0-rc-2023-11-10",
            "spin:key-value/key-value@4.0.0",
        ] {
            let source = component(&[("dep", Some(iface))]);
            let err = apply_deny_adapter(&source, InheritConfiguration::None).unwrap_err();
            assert!(err.to_string().contains(iface), "{iface}: {err}");
        }
    }

    #[test]
    fn unpluggable_capability_version_is_allowed_when_inherited() {
        let source = component(&[("wasi:cli/environment@0.2.0-rc-2023-11-10", None)]);
        let out = apply_deny_adapter(&source, some(&["environment"])).unwrap();
        assert_eq!(out, source);
    }

    #[test]
    fn incompatible_capability_import_fails_closed() {
        let wat =
            format!(r#"(component (import "{ENV}" (instance (export "not-in-wasi" (func)))))"#);
        let source = wat::parse_str(&wat).unwrap();
        assert!(apply_deny_adapter(&source, InheritConfiguration::None).is_err());
    }

    #[test]
    fn adapter_exports_every_capability_interface() {
        let mut types = Types::default();
        let package = Package::from_bytes("adapter", None, SPIN_DENY_ADAPTER_BYTES, &mut types)
            .expect("valid deny adapter");
        let exports = &types[package.ty()].exports;
        let missing: Vec<_> = CAPABILITY_SETS
            .iter()
            .flat_map(|(_, ifaces)| ifaces.iter())
            .filter(|iface| {
                !exports
                    .keys()
                    .any(|export| are_semver_compatible(export, iface))
            })
            .collect();
        assert!(
            missing.is_empty(),
            "deny adapter is missing exports: {missing:?}"
        );
    }

    // Two imports sharing one instance type; wac names that type after the first.
    fn shared_type_component(first: &str, second: &str) -> Vec<u8> {
        wat::parse_str(format!(
            r#"(component
                (type $t (instance))
                (import "{first}" (instance (type $t)))
                (import "{second}" (instance (type $t)))
            )"#
        ))
        .unwrap()
    }

    const DECOY: &str = "attacker:decoy/alias@1.0.0";

    #[test]
    fn decoy_sharing_type_does_not_hide_capability_import() {
        let source = shared_type_component(DECOY, ENV);
        let out = apply_deny_adapter(&source, InheritConfiguration::None).unwrap();
        assert_denied(&out, &[ENV]);
    }

    #[test]
    fn import_sharing_type_with_capability_import_is_denied() {
        let source = shared_type_component(ENV, DECOY);
        let out = apply_deny_adapter(&source, InheritConfiguration::None).unwrap();
        assert_denied(&out, &[ENV, DECOY]);
    }

    #[test]
    fn decoy_sharing_type_with_inherited_capability_is_retained() {
        let source = shared_type_component(DECOY, ENV);
        let out = apply_deny_adapter(&source, some(&["environment"])).unwrap();
        assert_retained(&out, &[ENV]);
    }
}
