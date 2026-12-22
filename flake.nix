{
  description = "Koppa: durable agent runtime foundation";
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    crane.url = "github:ipetkov/crane";
  };
  outputs = { self, nixpkgs, crane }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ];
      each = nixpkgs.lib.genAttrs systems;
      pkgsFor = system: import nixpkgs { inherit system; };
    in {
      devShells = each (system: let p = pkgsFor system; in {
        default = p.mkShell {
          packages = with p; [ cargo rustc rustfmt clippy git python3 jq sqlite caddy
            cargo-deny gitleaks shellcheck nixfmt tlaplus lean4 pkg-config unzip curl ]
            ++ p.lib.optionals p.stdenv.isLinux [ bubblewrap ];
        };
      });
      packages = each (system: let
        p = pkgsFor system;
        c = crane.mkLib p;
        args = { pname = "koppa"; version = "0.1.0"; src = c.cleanCargoSource self; strictDeps = true; };
      in { default = c.buildPackage (args // { cargoArtifacts = c.buildDepsOnly args; }); });
      checks = each (system: { build = self.packages.${system}.default; });
      formatter = each (system: (pkgsFor system).nixfmt);
    };
}
