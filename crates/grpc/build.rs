use std::collections::BTreeMap;
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};

use miden_node_proto_build::{rpc_api_descriptor, rpc_v2_api_descriptor};
use miette::IntoDiagnostic;

const RPC_STD_DIR: &str = "rpc/std";
const RPC_NOSTD_DIR: &str = "rpc/nostd";

const RPC_STD_WRAPPER: &str = "rpc_std.rs";
const RPC_NOSTD_WRAPPER: &str = "rpc_nostd.rs";

fn main() -> miette::Result<()> {
    // Proto definitions come from build-dependency crates. Cargo automatically re-runs this
    // script when those crates change. This directive opts out of the default behavior of
    // re-running on every source file change.
    // https://doc.rust-lang.org/cargo/reference/build-scripts.html#rerun-if-changed
    println!("cargo::rerun-if-changed=build.rs");

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").into_diagnostic()?);

    compile_tonic_client_proto(&out_dir)?;

    generate_wrapper(&out_dir, RPC_STD_DIR, RPC_STD_WRAPPER)?;
    generate_wrapper(&out_dir, RPC_NOSTD_DIR, RPC_NOSTD_WRAPPER)?;

    Ok(())
}

// PROST CONFIGURATION
// ===============================================================================================

/// Builds a prost config that resolves the canonical object schemas to `miden-objects` types.
///
/// The node's descriptors embed the object schemas they import. These paths make prost reference
/// the types `miden-objects` already defines, so the conversions it ships apply to them.
fn canonical_object_config() -> tonic_prost_build::Config {
    let mut config = tonic_prost_build::Config::new();
    for (proto_path, rust_path) in miden_objects::EXTERN_PATHS {
        config.extern_path(*proto_path, *rust_path);
    }
    config
}

// NODE RPC CLIENT PROTO CODEGEN
// ===============================================================================================

/// Generates the Rust protobuf bindings for the RPC client.
fn compile_tonic_client_proto(out_dir: &Path) -> miette::Result<()> {
    let file_descriptors = rpc_api_descriptors();

    let std_out = out_dir.join(RPC_STD_DIR);
    let nostd_out = out_dir.join(RPC_NOSTD_DIR);
    fs::create_dir_all(&std_out).into_diagnostic()?;
    fs::create_dir_all(&nostd_out).into_diagnostic()?;

    let mut prost_config = canonical_object_config();
    prost_config.skip_debug(["RegisterAccountRequest", "IsInvitationCodeValidRequest"]);

    let mut web_tonic_prost_config = canonical_object_config();
    web_tonic_prost_config.skip_debug(["RegisterAccountRequest", "IsInvitationCodeValidRequest"]);

    // Use BTreeMap so the no_std bindings don't depend on std::collections::HashMap
    web_tonic_prost_config.btree_map(["."]);

    // Generate the header of the user facing server from its proto file
    tonic_prost_build::configure()
        .build_client(true)
        .build_transport(false)
        .build_server(false)
        .out_dir(&nostd_out)
        .compile_fds_with_config(file_descriptors.clone(), web_tonic_prost_config)
        .into_diagnostic()?;

    tonic_prost_build::configure()
        .build_client(true)
        .build_server(false)
        .out_dir(&std_out)
        .compile_fds_with_config(file_descriptors, prost_config)
        .into_diagnostic()?;

    Ok(())
}

/// Returns the descriptors of every node RPC API version that the client supports.
///
/// The descriptor set of each version embeds the schemas that it imports. The versions share most
/// of these schemas, and prost must generate each file only once.
fn rpc_api_descriptors() -> tonic_prost_build::FileDescriptorSet {
    let mut descriptors = rpc_api_descriptor();
    for file in rpc_v2_api_descriptor().file {
        if !descriptors.file.iter().any(|known| known.name == file.name) {
            descriptors.file.push(file);
        }
    }
    descriptors
}

// WRAPPER GENERATION
// ===============================================================================================

/// Scans `out_dir/subdir/` for generated `.rs` files and produces a single wrapper file at
/// `out_dir/wrapper_name` that re-exports each file as a module via `include!`.
///
/// The wrapper converts the file names into nested module declarations. Files that share a prefix
/// share the parent modules:
///
/// ```ignore
/// #[allow(clippy::doc_markdown, ...)]
/// pub mod foo {
///     pub mod bar { include!(concat!(env!("OUT_DIR"), "/subdir/foo.bar.rs")); }
///     pub mod baz { include!(concat!(env!("OUT_DIR"), "/subdir/foo.baz.rs")); }
/// }
/// ```
fn generate_wrapper(out_dir: &Path, subdir: &str, wrapper_name: &str) -> miette::Result<()> {
    let dir = out_dir.join(subdir);

    // Discover all generated .rs files in the output directory
    let mut mod_names: Vec<String> = fs::read_dir(&dir)
        .into_diagnostic()?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().into_string().ok()?;
            name.strip_suffix(".rs").map(str::to_owned)
        })
        .collect();
    mod_names.sort();

    let mut tree = ModuleTree::default();
    for mod_name in &mod_names {
        tree.insert(mod_name);
    }

    let allow_attr = "#[allow(clippy::doc_markdown, clippy::struct_field_names, \
                      clippy::trivially_copy_pass_by_ref, clippy::large_enum_variant)]";

    let mut wrapper = String::new();
    for (name, module) in &tree.children {
        writeln!(wrapper, "{allow_attr}\npub mod {name} {{ {} }}", module.render(subdir))
            .into_diagnostic()?;
    }

    fs::write(out_dir.join(wrapper_name), wrapper).into_diagnostic()?;

    Ok(())
}

/// Module tree built from the generated file names. Packages that share a prefix, such as
/// `miden.node.v1` and `miden.node.v2`, share their parent modules.
#[derive(Default)]
struct ModuleTree {
    file: Option<String>,
    children: BTreeMap<String, ModuleTree>,
}

impl ModuleTree {
    fn insert(&mut self, mod_name: &str) {
        let module = mod_name
            .split('.')
            .fold(self, |module, name| module.children.entry(name.to_owned()).or_default());
        module.file = Some(mod_name.to_owned());
    }

    fn render(&self, subdir: &str) -> String {
        let include = self
            .file
            .iter()
            .map(|file| format!("include!(concat!(env!(\"OUT_DIR\"), \"/{subdir}/{file}.rs\"));"));
        let children = self
            .children
            .iter()
            .map(|(name, child)| format!("pub mod {name} {{ {} }}", child.render(subdir)));
        include.chain(children).collect::<Vec<_>>().join(" ")
    }
}
