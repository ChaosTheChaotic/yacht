{
  description = "Clipboard history for the TTY, framebuffer apps and Wayland";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    gitignore = {
      url = "github:hercules-ci/gitignore.nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
      rust-overlay,
      gitignore,
    }:
    # Linux only because of forkpty, wl-clipboard and systemd user units
    flake-utils.lib.eachSystem [ "x86_64-linux" "aarch64-linux" ] (
      system:
      let
        pname = "yacht";
        version = "0.1.0";
        overlays = [ (import rust-overlay) ];
        pkgs = (import nixpkgs) { inherit system overlays; };

        toolchain = pkgs.rust-bin.stable.latest.minimal.override {
          extensions = [ "rust-src" ];
        };
        platform = pkgs.makeRustPlatform {
          cargo = toolchain;
          rustc = toolchain;
        };

        src = pkgs.lib.cleanSourceWith {
          name = "${pname}-clean-src";
          src = ./.;
          filter = gitignore.lib.gitignoreFilterWith {
            basePath = ./.;
            # Files the Rust build doesnt read, so editing them doesnt rebuild
            extraRules = ''
              flake.*
              nix/
              scripts/
              contrib/
              LICENSE.md
              README.md
              PROTOCOL.md
            '';
          };
        };

        drv = platform.buildRustPackage {
          inherit src pname version;
          doCheck = true;
          dontCargoUseSystemLibs = true;
          cargoLock.lockFile = ./Cargo.lock;
          meta = {
            description = "Clipboard history for the TTY, framebuffer apps and Wayland";
            mainProgram = pname;
          };
        };
      in
      {
        packages = {
          default = self.packages.${system}.${pname};
          ${pname} = drv;
          # Built against this nixpkgs' Qt
          qt-bridge = pkgs.callPackage ./nix/qt-bridge.nix { };
        };
        devShells.default = pkgs.mkShell {
          nativeBuildInputs = [
            (pkgs.rust-bin.stable.latest.minimal.override {
              extensions = [ "rust-src" ];
            })
          ];
          RUST_SRC_PATH = "${toolchain}/lib/rustlib/src/rust/library";
        };
      }
    )
    # Outside eachSystem, which would nest these under <system>
    // {
      lib.wrapQtApp = import ./nix/wrap-qt-app.nix;
      nixosModules.default = import ./nix/nixos-module.nix self;
      homeManagerModules.default = import ./nix/hm-module.nix self;
    };
}
