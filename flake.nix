{
  description = "Koppa: durable agent runtime foundation";
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    # nixpkgs dropped x86_64-darwin after 26.05; only that system uses this pin.
    nixpkgs-x86-darwin.url = "github:NixOS/nixpkgs/nixpkgs-26.05-darwin";
    crane.url = "github:ipetkov/crane";
    # Pinned so advisory checks run offline against a known snapshot.
    advisory-db = {
      url = "github:rustsec/advisory-db";
      flake = false;
    };
  };
  outputs =
    {
      self,
      nixpkgs,
      nixpkgs-x86-darwin,
      crane,
      advisory-db,
    }:
    let
      inherit (nixpkgs) lib;
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
      perSystem = lib.genAttrs systems (
        system:
        let
          source = if system == "x86_64-darwin" then nixpkgs-x86-darwin else nixpkgs;
          p = import source { inherit system; };
          craneLib = crane.mkLib p;
          python = p.python3.withPackages (ps: [ ps.jsonschema ]);
          formalTools = [
            p.tlaplus
            p.lean4
            python
          ];
          args = {
            pname = "koppa";
            version = "0.1.0";
            src = craneLib.cleanCargoSource self;
            strictDeps = true;
            nativeBuildInputs = [ p.pkg-config ];
            buildInputs = [ p.sqlite ];
          };
          cargoArtifacts = craneLib.buildDepsOnly args;
          # Host integration (sandbox, HTTP, Git) runs in scripts/check, not in
          # the Nix build sandbox, so the package only runs unit tests.
          koppa = craneLib.buildPackage (
            args
            // {
              inherit cargoArtifacts;
              cargoTestExtraArgs = "--workspace --lib";
            }
          );
          check =
            name: tools: script:
            p.runCommand "koppa-${name}" { nativeBuildInputs = tools; } ''
              cp -r ${self} src && chmod -R u+w src && cd src && patchShebangs scripts
              export HOME=$TMPDIR
              ${script}
              touch $out
            '';
        in
        {
          packages.default = koppa;
          checks = {
            build = koppa;
            clippy = craneLib.cargoClippy (
              args
              // {
                inherit cargoArtifacts;
                cargoClippyExtraArgs = "--workspace --all-targets --all-features -- -D warnings";
              }
            );
            fmt = craneLib.cargoFmt { inherit (args) pname version src; };
            formal = check "formal" formalTools "./scripts/formal";
            schemas = check "schemas" [ python ] "python3 scripts/check-schemas";
            scripts = check "scripts" [
              p.shellcheck
              p.nixfmt
            ] "shellcheck $(grep -lE '^#!.*bash' scripts/*) && nixfmt --check flake.nix";
          };
          formatter = p.nixfmt;
          devShells.default = p.mkShell {
            KOPPA_ADVISORY_DB = "${advisory-db}";
            KOPPA_ADVISORY_DATE = advisory-db.lastModifiedDate;
            packages =
              formalTools
              ++ (with p; [
                cargo
                rustc
                rustfmt
                clippy
                git
                jq
                sqlite
                caddy
                cargo-audit
                cargo-deny
                gitleaks
                shellcheck
                nixfmt
                pkg-config
                curl
              ])
              ++ lib.optionals p.stdenv.hostPlatform.isLinux [
                p.bubblewrap
                p.util-linux
              ];
          };
        }
      );
      select = name: lib.mapAttrs (_: outputs: outputs.${name}) perSystem;
    in
    {
      packages = select "packages";
      checks = select "checks";
      formatter = select "formatter";
      devShells = select "devShells";
    };
}
