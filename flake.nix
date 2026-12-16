{
  description = "syncplay-mpv: Native mpv Syncplay client with Wayland IME bar";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    crane.url = "github:ipetkov/crane";
  };

  outputs = { self, nixpkgs, flake-utils, crane }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = nixpkgs.legacyPackages.${system};
        craneLib = crane.mkLib pkgs;

        rustSrc = craneLib.cleanCargoSource ./.;
        buildInputs = with pkgs; [ gtk4 gtk4-layer-shell glib ];
        rustToolchainDeps = with pkgs; [ pkg-config clang mold ];
        fastLinkerFlags = "-C linker=${pkgs.clang}/bin/clang -C link-arg=-fuse-ld=mold";

        commonArgs = {
          pname = "syncplay-mpv";
          version = "0.1.0";
          src = rustSrc;
          strictDeps = true;
          nativeBuildInputs = rustToolchainDeps;
          inherit buildInputs;
          RUSTFLAGS = fastLinkerFlags;
        };

        cargoArtifacts = craneLib.buildDepsOnly commonArgs;

        syncplayBins = craneLib.buildPackage (commonArgs // {
          inherit cargoArtifacts;
          doCheck = false;
        });

        syncplayMpv = pkgs.stdenv.mkDerivation {
          pname = "syncplay-mpv";
          version = "0.1.0";
          dontUnpack = true;
          dontBuild = true;

          nativeBuildInputs = with pkgs; [ wrapGAppsHook4 makeWrapper ];
          inherit buildInputs;

          installPhase = ''
            runHook preInstall
            mkdir -p $out/bin
            cp -a ${syncplayBins}/bin/* $out/bin/
            install -Dm644 ${./mpv/syncplay_ui.lua} $out/share/syncplay-mpv/syncplay_ui.lua
            install -Dm644 ${./assets/syncplay-mpv.desktop} $out/share/applications/syncplay-mpv.desktop
            install -Dm644 ${./assets/syncplay-mpv.svg} $out/share/icons/hicolor/scalable/apps/syncplay-mpv.svg
            runHook postInstall
          '';

          preFixup = ''
            gappsWrapperArgs+=(
              --set SYNCPLAY_MPV_LUA "$out/share/syncplay-mpv/syncplay_ui.lua"
              --set SYNCPLAY_IME_BAR "$out/bin/syncplay-ime-bar"
              --set SYNCPLAY_LAUNCHER "$out/bin/syncplay-launcher"
              --set SYNCPLAY_CONFIG "$out/bin/syncplay-config"
              --suffix PATH : "${pkgs.lib.makeBinPath [ pkgs.mpv ]}"
              --prefix LD_LIBRARY_PATH : "${pkgs.lib.makeLibraryPath [ pkgs.gtk4-layer-shell ]}"
            )
          '';
        };
      in {
        checks = {
          clippy = craneLib.cargoClippy (commonArgs // {
            inherit cargoArtifacts;
            cargoClippyExtraArgs = "--workspace --all-targets -- -D warnings";
          });

          tests = craneLib.cargoTest (commonArgs // {
            inherit cargoArtifacts;
            nativeCheckInputs = [ pkgs.mpv ];
            SYNCPLAY_MPV_LUA = "${./mpv}/syncplay_ui.lua";
          });
        };

        devShells.default = pkgs.mkShell {
          nativeBuildInputs = rustToolchainDeps;
          inherit buildInputs;
          packages = with pkgs; [
            rustc
            cargo
            rust-analyzer
            clippy
            rustfmt
            mpv
            lua-language-server
          ];
          RUSTFLAGS = fastLinkerFlags;
          # Needed so gtk4-layer-shell preloads cleanly during `cargo run`
          LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath buildInputs;
        };

        packages = {
          syncplay-mpv = syncplayMpv;
        } // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          default = syncplayMpv;
        };
      });
}
