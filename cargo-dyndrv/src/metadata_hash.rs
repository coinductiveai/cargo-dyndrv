//! Deterministic, CA-friendly `-C metadata=` hashing.
//!
//! Cargo's `-C metadata=` disambiguates symbols from different builds of the
//! same crate. Hashing derivation paths or source store paths into it breaks
//! Nix content-addressed early-cutoff because any upstream edit changes every
//! downstream compiler command line. Instead, we hash Cargo's stable unit
//! identity with SHA-256: `(pkg_id, target, features, profile, platform, mode,
//! direct_dep_metadata_hashes)`.

use std::path::Path;

use harmonia_utils_hash::{Algorithm::SHA256, Context, HashView as _};

use crate::unit_graph::{CompileMode, DebugInfo, Profile, TrimPaths, Unit};

struct MetadataHasher(Context);

impl MetadataHasher {
    fn new() -> Self {
        Self(Context::new(SHA256))
    }

    fn bytes(&mut self, data: &[u8]) {
        self.0.update((data.len() as u64).to_le_bytes());
        self.0.update(data);
    }

    fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }

    fn opt_str(&mut self, s: Option<&str>) {
        match s {
            None => self.0.update([0u8]),
            Some(s) => {
                self.0.update([1u8]);
                self.str(s);
            }
        }
    }

    fn str_slice(&mut self, items: &[String]) {
        self.0.update((items.len() as u64).to_le_bytes());
        for item in items {
            self.str(item);
        }
    }

    fn bool(&mut self, value: bool) {
        self.0.update([u8::from(value)]);
    }

    fn u32(&mut self, value: u32) {
        self.0.update(value.to_le_bytes());
    }

    fn opt_u32(&mut self, value: Option<u32>) {
        match value {
            None => self.0.update([0u8]),
            Some(v) => {
                self.0.update([1u8]);
                self.u32(v);
            }
        }
    }

    fn profile(&mut self, profile: &Profile) {
        self.str(&profile.name);
        self.str(&profile.opt_level);
        self.str(&profile.lto);
        self.opt_str(profile.codegen_backend.as_deref());
        self.opt_u32(profile.codegen_units);
        match &profile.debuginfo {
            DebugInfo::Level(level) => {
                self.0.update([0u8]);
                self.u32(*level);
            }
            DebugInfo::Named(name) => {
                self.0.update([1u8]);
                self.str(name);
            }
        }
        self.opt_str(profile.split_debuginfo.as_deref());
        self.bool(profile.debug_assertions);
        self.bool(profile.overflow_checks);
        self.bool(profile.rpath);
        self.bool(profile.incremental);
        self.str(&profile.panic);
        self.opt_str(profile.strip.named());
        self.str_slice(&profile.rustflags);
        match &profile.trim_paths {
            TrimPaths::Named(name) => {
                self.0.update([0u8]);
                self.str(name);
            }
            TrimPaths::List(list) => {
                self.0.update([1u8]);
                self.str_slice(list);
            }
        }
    }

    fn mode(&mut self, mode: CompileMode) {
        let tag: u8 = match mode {
            CompileMode::Test => 0,
            CompileMode::Build => 1,
            CompileMode::Check => 2,
            CompileMode::Doc => 3,
            CompileMode::Doctest => 4,
            CompileMode::Docscrape => 5,
            CompileMode::RunCustomBuild => 6,
        };
        self.0.update([tag]);
    }

    fn finish_hex(self) -> String {
        let digest = self.0.finish();
        let bytes = digest.digest_bytes();
        format!(
            "{:016x}",
            u64::from_be_bytes(bytes[..8].try_into().expect("sha256 digest is 32 bytes"))
        )
    }
}

/// Computes a deterministic 16-hex-char metadata hash for `unit`.
///
/// `direct_dep_hashes` must contain `(extern_crate_name, dep_metadata_hash)`
/// pairs; they are sorted internally so dependency ordering does not perturb
/// the hash.
pub fn compute(unit: &Unit, crate_relative: &Path, direct_dep_hashes: &[(&str, &str)]) -> String {
    let mut hasher = MetadataHasher::new();
    hasher.str(&unit.pkg_id);
    hasher.bytes(crate_relative.as_os_str().as_encoded_bytes());
    hasher.str_slice(&unit.target.kind);
    hasher.str_slice(&unit.target.crate_types);
    hasher.str(&unit.target.name);
    hasher.str(&unit.target.edition);
    hasher.str_slice(&unit.features);
    hasher.profile(&unit.profile);
    hasher.opt_str(unit.platform.as_deref());
    hasher.mode(unit.mode);

    let mut deps = direct_dep_hashes.to_vec();
    deps.sort_unstable();
    hasher.0.update((deps.len() as u64).to_le_bytes());
    for (extern_name, dep_hash) in deps {
        hasher.str(extern_name);
        hasher.str(dep_hash);
    }

    hasher.finish_hex()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::unit_graph::{Strip, StripInner, Target};

    use super::*;

    fn sample_unit() -> Unit {
        Unit {
            pkg_id: "registry+https://github.com/rust-lang/crates.io-index#foo@1.0.0".to_owned(),
            target: Target {
                kind: vec!["lib".to_owned()],
                crate_types: vec!["lib".to_owned()],
                name: "foo".to_owned(),
                src_path: PathBuf::from("/some/host/path/src/lib.rs"),
                edition: "2024".to_owned(),
            },
            profile: Profile {
                name: "release".to_owned(),
                opt_level: "3".to_owned(),
                lto: "false".to_owned(),
                codegen_backend: None,
                codegen_units: None,
                debuginfo: DebugInfo::Level(0),
                split_debuginfo: None,
                debug_assertions: false,
                overflow_checks: false,
                rpath: false,
                incremental: false,
                panic: "unwind".to_owned(),
                strip: Strip::Resolved(StripInner::None),
                rustflags: Vec::new(),
                trim_paths: TrimPaths::Named("none".to_owned()),
            },
            platform: Some("x86_64-unknown-linux-gnu".to_owned()),
            mode: CompileMode::Build,
            features: vec!["default".to_owned()],
            dependencies: Vec::new(),
        }
    }

    #[test]
    fn deterministic_and_ignores_host_src_path() {
        let mut u1 = sample_unit();
        let mut u2 = sample_unit();
        u2.target.src_path = PathBuf::from("/completely/different/vendor/dir/src/lib.rs");

        let h1 = compute(&u1, Path::new("src/lib.rs"), &[("bar", "0123456789abcdef")]);
        let h2 = compute(&u2, Path::new("src/lib.rs"), &[("bar", "0123456789abcdef")]);
        assert_eq!(h1.len(), 16);
        assert_eq!(h1, h2);

        // Dependency order does not change the hash.
        let h3 = compute(
            &u1,
            Path::new("src/lib.rs"),
            &[("b", "2222222222222222"), ("a", "1111111111111111")],
        );
        let h4 = compute(
            &u1,
            Path::new("src/lib.rs"),
            &[("a", "1111111111111111"), ("b", "2222222222222222")],
        );
        assert_eq!(h3, h4);

        // Changing features changes the hash.
        u1.features.push("extra".to_owned());
        let h5 = compute(&u1, Path::new("src/lib.rs"), &[("bar", "0123456789abcdef")]);
        assert_ne!(h1, h5);
    }
}
