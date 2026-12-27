{
  lib,
  stdenv,
  runCommand,
  buildPackages,
  rustPlatform,
  writeExtern,
  cargo-dyndrv,
  clippy ? null,
  defaultCargoCommand ? "build",
}:
{
  extern ? { },
  pname ? "",
  version ? "",
  name ?
    if defaultCargoCommand == "build" then
      "${pname}-${version}"
    else
      "${pname}-${version}-${defaultCargoCommand}",
  # What cargo-dyndrv makes of the workspace:
  # - "build": the selected packages. Each output names a root target.
  # - "test": builds and runs every test `cargo test` would; one output, "test".
  # - "clippy": lints every target `cargo clippy --all-targets` would; one
  #   output, "clippy".
  cargoCommand ? defaultCargoCommand,
  # After `--`: test binary arguments for "test", clippy-driver arguments
  # such as [ "-D" "warnings" ] for "clippy".
  cargoCommandArgs ? [ ],
  # Extra flags for "clippy" (cargo flags before `--`, and optionally `"--"`
  # followed by clippy-driver arguments such as `[ "--workspace" "--" "-D" "warnings" ]`).
  cargoClippyFlags ? [ ],
  # Extra flags for "test" (cargo flags before `--`, and optionally `"--"`
  # followed by test binary arguments such as `[ "--workspace" "--" "--nocapture" ]`).
  cargoTestFlags ? [ ],
  # Cargo profile to build with. "release" by default; "debug" or "dev" uses
  # `[profile.dev]` (omits `--profile`/`--release`).
  buildType ? "release",
  # Optional fast linker package (e.g. `pkgs.wild` or `pkgs.mold`) or path to
  # linker binary used for binary/dylib/proc-macro links.
  linker ? null,
  # Whether generated crate derivations may substitute from CA binary caches
  # (e.g. Harmonia `/build-trace-v2/*.doi`).
  # - `true` (default): `"deps"` (substitute third-party deps, skip local workspace crates)
  # - `false`: `"0"` (disable substitutes on all drvs)
  # - `"0"` | `"deps"` | `"1"` | `"all"`: passed directly to `CARGO_DYNDRV_ALLOW_SUBSTITUTES`
  allowSubstitutes ? true,
  # Set `preferLocalBuild = true` on local workspace crate derivations so small
  # workspace edits build locally without SSH copy overhead while third-party
  # deps can still offload to remote builders.
  preferLocalWorkspace ? false,
  # Emit separate `-rmeta` (`-Z no-codegen`) derivations for non-`opt-level=0`
  # libraries to pipeline metadata ahead of codegen.
  pipelineRmeta ? false,
  # Optional parallel rustc frontend thread count (`-Z threads=<N>`).
  rustcThreads ? null,
  # Optional rustc codegen backend (e.g. `"cranelift"` -> `-Z codegen-backend=cranelift`
  # for non-proc-macro, non-build-script crates).
  codegenBackend ? null,
  outputs ? lib.optional (cargoCommand != "build") cargoCommand,
  ...
}@args:
let
  dyndrvAsCargo = runCommand "cargo-dyndrv-cargo" { } ''
    mkdir -p $out/bin
    ln -s ${lib.getExe buildPackages.cargo-dyndrv} $out/bin/cargo
  '';

  # Split a flag list at the first `"--"` into cargo flags and post-`--` args.
  splitAtDoubleDash =
    flags:
    let
      idx = lib.lists.findFirstIndex (f: f == "--") null flags;
    in
    if idx == null then
      {
        cargo = flags;
        post = [ ];
      }
    else
      {
        cargo = lib.sublist 0 idx flags;
        post = lib.sublist (idx + 1) (builtins.length flags - idx - 1) flags;
      };

  extraCommandFlags = splitAtDoubleDash (
    if cargoCommand == "clippy" then
      cargoClippyFlags
    else if cargoCommand == "test" then
      cargoTestFlags
    else
      [ ]
  );

  effectiveCommandArgs = extraCommandFlags.post ++ cargoCommandArgs;

  # The flags of nixpkgs' cargoBuildHook, so that every command plans the same
  # graph and shares derivations with the others.
  cargoFlags = [
    "-j"
    "$NIX_BUILD_CORES"
    "--target"
    stdenv.hostPlatform.rust.rustcTargetSpec
    "--offline"
  ]
  ++ lib.optionals (buildType != "debug" && buildType != "dev") [
    "--profile"
    buildType
  ]
  ++ lib.optional (args.buildNoDefaultFeatures or false) "--no-default-features"
  ++ lib.optional (
    args.buildFeatures or [ ] != [ ]
  ) "--features=${lib.concatStringsSep "," args.buildFeatures}"
  ++ (args.cargoBuildFlags or [ ])
  ++ extraCommandFlags.cargo;

  baseDerivation = rustPlatform.buildRustPackage (
    (lib.removeAttrs args [
      "extern"
      "cargoCommand"
      "cargoCommandArgs"
      "cargoClippyFlags"
      "cargoTestFlags"
      "buildType"
      "linker"
      "allowSubstitutes"
      "preferLocalWorkspace"
      "pipelineRmeta"
      "rustcThreads"
      "codegenBackend"
    ])
    // {
      name = "cargo-dyndrv-${cargoCommand}";
      preferLocalBuild = true;

      env =
        (args.env or { })
        // {
          # The cargo of the rust platform, not nixpkgs' default, so that the
          # graph is planned by the toolchain that builds it.
          CARGO = lib.getExe' rustPlatform.rust.cargo "cargo";
          EXTERN_PATH = writeExtern extern;
          HOST_CC = lib.getExe buildPackages.stdenv.cc;
          # NIX_BUILD_TOP seems like it would be convenient, but it is also set in dev shells
          CARGO_DYNDRV_IN_DRV = "";
          CARGO_DYNDRV_ALLOW_SUBSTITUTES =
            if builtins.isString allowSubstitutes then
              allowSubstitutes
            else if allowSubstitutes then
              "deps"
            else
              "0";
        }
        // lib.optionalAttrs preferLocalWorkspace {
          CARGO_DYNDRV_PREFER_LOCAL_WORKSPACE = "1";
        }
        // lib.optionalAttrs pipelineRmeta {
          CARGO_DYNDRV_PIPELINE_RMETA = "1";
        }
        // lib.optionalAttrs (rustcThreads != null) {
          CARGO_DYNDRV_RUSTC_THREADS = toString rustcThreads;
        }
        // lib.optionalAttrs (codegenBackend != null) {
          CARGO_DYNDRV_CODEGEN_BACKEND = toString codegenBackend;
        }
        // lib.optionalAttrs (linker != null) {
          CARGO_DYNDRV_LINKER =
            if lib.isDerivation linker then lib.getExe linker else toString linker;
        };
      nativeBuildInputs = (args.nativeBuildInputs or [ ]) ++ [
        dyndrvAsCargo
      ];

      # Each output is a derivation
      outputs = lib.map (name: "${name}.drv") outputs;

      buildPhase = ''
        runHook preBuild
        ${lib.optionalString (cargoCommand == "clippy" && clippy != null) ''
          if [ -z "''${CLIPPY_DRIVER:-}" ] && [ ! -x "$(dirname "$(command -v rustc)")/clippy-driver" ]; then
            export CLIPPY_DRIVER="${lib.getExe' clippy "clippy-driver"}"
          fi
        ''}
        cargo ${cargoCommand} ${lib.concatStringsSep " " cargoFlags} ${
          lib.optionalString (
            effectiveCommandArgs != [ ]
          ) "-- ${lib.escapeShellArgs effectiveCommandArgs}"
        }
        runHook postBuild
      '';

      doCheck = false;
      dontInstall = false;
      dontCargoInstall = true;
      dontFixup = true;

      requiredSystemFeatures = [ "builder-rpc-v0" ];

      # nixpgks stdenv assumes $out exists, but it does not with builder-rpc-v0
      out = "/nonexistant";

      __contentAddressed = true;
      outputHashMode = "text";
      outputHashAlgo = "sha256";

    }
  );

in
runCommand name
  {
    preferLocalBuild = true;
    passthru.base = baseDerivation;
    inherit outputs;

    out = "/nonexistant";

    __contentAddressed = true;
    outputHashMode = "recursive";
    outputHashAlgo = "sha256";
  }
  (
    lib.concatMapStringsSep "\n" (output: ''
      ln -sL ${
        builtins.outputOf baseDerivation.${"${output}.drv"}.outPath "out"
      } ${builtins.placeholder output}
    '') outputs
  )
