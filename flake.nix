{
  description = "clapfig development and release tools";

  inputs = {
    nixpkgs.url = "git+https://github.com/NixOS/nixpkgs?ref=nixpkgs-unstable&rev=478c8314389ef60a6286b825d8ab363ab62f73bd&shallow=1";
    rust-overlay = {
      url = "git+https://github.com/oxalica/rust-overlay?ref=master&rev=1928353e39033deab9c4e158c48ece41258878ce&shallow=1";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      nixpkgs,
      rust-overlay,
      ...
    }:
    let
      systems = [
        "aarch64-darwin"
        "aarch64-linux"
        "x86_64-linux"
      ];
    in
    {
      devShells = nixpkgs.lib.genAttrs systems (
        system:
        let
          pkgs = import nixpkgs {
            inherit system;
            overlays = [ rust-overlay.overlays.default ];
          };
          # macOS uses Xcode's compiler and SDK when Cargo links binaries.
          rust = (pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml).overrideAttrs (
            pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isDarwin {
              propagatedBuildInputs = [ ];
              depsHostHostPropagated = [ ];
              depsTargetTargetPropagated = [ ];
            }
          );
          mkShell = if pkgs.stdenv.hostPlatform.isDarwin then pkgs.mkShellNoCC else pkgs.mkShell;
          # scripts/nix-shell.sh computes the same hash to tell whether it
          # already runs inside this checkout's current shell.
          shellId = builtins.hashString "sha256" (
            builtins.readFile ./flake.nix
            + builtins.readFile ./flake.lock
            + builtins.readFile ./rust-toolchain.toml
            + builtins.readFile ./scripts/cache-env.sh
          );
          tools = with pkgs; [
            rust
            cargo-release
            sccache
            doppler
            git
            jq
            lefthook
            markdownlint-cli
            prettier
            python3
            shellcheck
          ];
          shellHook = ''
            export CLAPFIG_NIX_SHELL=${shellId}
            source ${./scripts/cache-env.sh} || exit 1
            ${pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isDarwin "unset MACOSX_DEPLOYMENT_TARGET"}
          '';
        in
        {
          default = mkShell {
            packages = tools;
            inherit shellHook;
          };
        }
      );
    };
}
