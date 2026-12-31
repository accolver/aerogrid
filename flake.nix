{
  description = "AeroGrid — cross-platform AeroSpace-compatible Rust tiling window manager";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      supportedSystems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
        "x86_64-darwin"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs supportedSystems (system: f nixpkgs.legacyPackages.${system});
      settingsLibPath = pkgs: pkgs.lib.makeLibraryPath (with pkgs; [
        libglvnd libx11 libxcursor libxi libxkbcommon libxrender wayland
      ]);
    in {
      packages = forAllSystems (pkgs: {
        default = pkgs.rustPlatform.buildRustPackage {
          pname = "aerogrid";
          version = "0.3.1";
          src = ./.;
          cargoLock.lockFile = ./Cargo.lock;
          cargoBuildFlags = [ "--bin" "aerogrid" "--bin" "aerogrid-daemon" ]
            ++ pkgs.lib.optionals pkgs.stdenv.isLinux [ "--bin" "aerogrid-settings" ];
          doCheck = false;

          postInstall = pkgs.lib.optionalString pkgs.stdenv.isLinux ''
            install -Dm644 packaging/linux/aerogrid.desktop $out/share/xsessions/aerogrid.desktop
            install -Dm644 packaging/linux/org.aerogrid.Settings.desktop $out/share/applications/org.aerogrid.Settings.desktop
            install -Dm644 docs/assets/aerogrid.svg $out/share/icons/hicolor/scalable/apps/aerogrid.svg
            substituteInPlace $out/share/xsessions/aerogrid.desktop \
              --replace-fail "aerogrid-daemon" "$out/bin/aerogrid-daemon"
            substituteInPlace $out/share/applications/org.aerogrid.Settings.desktop \
              --replace-fail "Exec=aerogrid-settings" "Exec=$out/bin/aerogrid-settings"
            install -Dm644 packaging/linux/aerogrid.service $out/share/systemd/user/aerogrid.service
            substituteInPlace $out/share/systemd/user/aerogrid.service \
              --replace-fail "/usr/bin/aerogrid-daemon" "$out/bin/aerogrid-daemon"

            install -Dm644 bridges/gnome-shell/metadata.json \
              $out/share/gnome-shell/extensions/aerogrid@aerogrid.io/metadata.json
            install -Dm644 bridges/gnome-shell/compat.js \
              $out/share/gnome-shell/extensions/aerogrid@aerogrid.io/compat.js
            install -Dm644 bridges/gnome-shell/protocol.js \
              $out/share/gnome-shell/extensions/aerogrid@aerogrid.io/protocol.js
            install -Dm644 bridges/gnome-shell/extension.js \
              $out/share/gnome-shell/extensions/aerogrid@aerogrid.io/extension.js

            install -Dm644 bridges/kwin-plasma6/metadata.json \
              $out/share/kwin/scripts/aerogrid/metadata.json
            install -Dm644 bridges/kwin-plasma6/contents/ui/main.qml \
              $out/share/kwin/scripts/aerogrid/contents/ui/main.qml
          '';

          # The settings window loads these libraries at runtime, after RPATH pruning.
          postFixup = pkgs.lib.optionalString pkgs.stdenv.isLinux ''
            patchelf --add-rpath "${settingsLibPath pkgs}" "$out/bin/aerogrid-settings"
          '';

          meta = with pkgs.lib; {
            description = "Cross-platform Rust tiling window manager mimicking AeroSpace";
            homepage = "https://github.com/accolver/aerogrid";
            license = with licenses; [ mit asl20 ];
            mainProgram = "aerogrid";
          };
        };
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          env = pkgs.lib.optionalAttrs pkgs.stdenv.isLinux {
            LD_LIBRARY_PATH = settingsLibPath pkgs;
          };
          packages = with pkgs; [
            rustc
            cargo
            rustfmt
            clippy
            nodejs
            dbus
          ];
        };
      });
    };
}
