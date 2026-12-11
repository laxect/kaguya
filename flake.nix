{
  description = "syncplay-mpv: Native mpv Syncplay client with Wayland IME bar";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, flake-utils }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = nixpkgs.legacyPackages.${system};
        nativeBuildInputs = with pkgs; [ pkg-config wrapGAppsHook4 makeWrapper ];
        buildInputs = with pkgs; [ gtk4 gtk4-layer-shell glib ];
      in {
        devShells.default = pkgs.mkShell {
          inherit nativeBuildInputs buildInputs;
          packages = with pkgs; [
            rustc
            cargo
            rust-analyzer
            clippy
            rustfmt
            mpv
            lua-language-server
          ];
          # Needed so gtk4-layer-shell preloads cleanly during `cargo run`
          LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath buildInputs;
        };

        packages.default = pkgs.rustPlatform.buildRustPackage {
          pname = "syncplay-mpv";
          version = "0.1.0";
          src = ./.;
          cargoLock.lockFile = ./Cargo.lock;
          inherit nativeBuildInputs buildInputs;
          nativeCheckInputs = [ pkgs.mpv ];

          postInstall = ''
            install -Dm644 mpv/syncplay_ui.lua $out/share/syncplay-mpv/syncplay_ui.lua
          '';

          preFixup = ''
            gappsWrapperArgs+=(
              --set SYNCPLAY_MPV_LUA "$out/share/syncplay-mpv/syncplay_ui.lua"
              --set SYNCPLAY_IME_BAR "$out/bin/syncplay-ime-bar"
              --set SYNCPLAY_LAUNCHER "$out/bin/syncplay-launcher"
              --prefix PATH : "${pkgs.lib.makeBinPath [ pkgs.mpv ]}"
              --prefix LD_LIBRARY_PATH : "${pkgs.lib.makeLibraryPath [ pkgs.gtk4-layer-shell ]}"
            )
          '';
        };
      });
}
