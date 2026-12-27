{
  lib,
  stdenv,
  runCommand,
  buildPackages,
  rustPlatform,
  writeExtern,
  cargo-dyndrv,
}:
{
  extern ? { },
  pname ? "",
  version ? "",
  name ? "${pname}-${version}",
  # What cargo-dyndrv makes of the workspace:
  # - "build": the selected packages. Each output names a root target.
  # - "test": builds and runs every test `cargo test` would; one output, "test".
  # - "clippy": lints every target `cargo clippy --all-targets` would; one
  #   output, "clippy".
  cargoCommand ? "build",
  # After `--`: test binary arguments for "test", clippy-driver arguments
  # such as [ "-D" "warnings" ] for "clippy".
  cargoCommandArgs ? [ ],
  # Optional fast linker package (e.g. `pkgs.wild` or `pkgs.mold`) or path to
  # linker binary used for binary/dylib/proc-macro links.
  linker ? null,
  # Whether generated crate derivations may substitute from CA binary caches
  # (e.g. Harmonia `/build-trace-v2/*.doi`).
  allowSubstitutes ? true,
  outputs ? lib.optional (cargoCommand != "build") cargoCommand,
  ...
}@args:
let
  dyndrvAsCargo = runCommand "cargo-dyndrv-cargo" { } ''
    mkdir -p $out/bin
    ln -s ${lib.getExe buildPackages.cargo-dyndrv} $out/bin/cargo
  '';

  buildType = args.buildType or "release";

  # The flags of nixpkgs' cargoBuildHook, so that every command plans the same
  # graph and shares derivations with the others.
  cargoFlags = [
    "-j"
    "$NIX_BUILD_CORES"
    "--target"
    stdenv.hostPlatform.rust.rustcTargetSpec
    "--offline"
  ]
  ++ lib.optionals (buildType != "debug") [
    "--profile"
    buildType
  ]
  ++ lib.optional (args.buildNoDefaultFeatures or false) "--no-default-features"
  ++ lib.optional (
    args.buildFeatures or [ ] != [ ]
  ) "--features=${lib.concatStringsSep "," args.buildFeatures}"
  ++ (args.cargoBuildFlags or [ ]);

  baseDerivation = rustPlatform.buildRustPackage (
    (lib.removeAttrs args [
      "extern"
      "cargoCommand"
      "cargoCommandArgs"
      "linker"
      "allowSubstitutes"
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
          CARGO_DYNDRV_ALLOW_SUBSTITUTES = if allowSubstitutes then "1" else "0";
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
        cargo ${cargoCommand} ${lib.concatStringsSep " " cargoFlags} ${
          lib.optionalString (cargoCommandArgs != [ ]) "-- ${lib.escapeShellArgs cargoCommandArgs}"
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
