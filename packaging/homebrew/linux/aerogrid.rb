# Linuxbrew Formula for AeroGrid (Bazzite / Fedora Atomic / Linux user-space installs).
# macOS users should use the Cask in `packaging/homebrew/aerogrid.rb`.
class Aerogrid < Formula
  desc "Cross-platform AeroSpace-compatible tiling window manager"
  homepage "https://github.com/accolver/aerogrid"
  url "https://github.com/accolver/aerogrid.git", branch: "main"
  license "MIT"
  head "https://github.com/accolver/aerogrid.git", branch: "main"

  depends_on "rust" => :build
  depends_on :linux

  def install
    system "cargo", "build", "--release", "--locked",
           "--bin", "aerogrid-daemon", "--bin", "aerogrid", "--bin", "aerogrid-settings"
    bin.install "target/release/aerogrid-daemon"
    bin.install "target/release/aerogrid-settings"
    bin.install "target/release/aerogrid"

    (share/"icons/hicolor/scalable/apps").install "docs/assets/aerogrid.svg"
    (share/"icons/hicolor/256x256/apps").install "crates/aero-settings/assets/aerogrid-icon.png" => "aerogrid.png"
    launcher = (buildpath/"packaging/linux/org.aerogrid.Settings.desktop").read
    (share/"applications").mkpath
    (share/"applications/org.aerogrid.Settings.desktop").write(
      launcher
        .sub("Exec=aerogrid-settings", "Exec=#{opt_bin}/aerogrid-settings")
        .sub("Icon=aerogrid", "Icon=#{opt_share}/icons/hicolor/256x256/apps/aerogrid.png"),
    )

    service_template = (buildpath/"packaging/linux/aerogrid-user.service.in").read
    (share/"systemd/user").mkpath
    (share/"systemd/user/aerogrid.service").write(
      service_template.gsub("@BINDIR@", opt_bin.to_s),
    )
  end

  def caveats
    <<~EOS
      For KDE Plasma 6 (including Bazzite), run
        aerogrid install-bridge kde
      For GNOME Wayland, run
        aerogrid install-bridge gnome
      Log out and back in, then enable AeroGrid Bridge in your desktop settings.

      To open Settings, run aerogrid-settings. If your desktop does not
      search Homebrew's share directory, install the launcher and icon for your user:
        mkdir -p ~/.local/share/applications ~/.local/share/icons/hicolor/scalable/apps ~/.local/share/icons/hicolor/256x256/apps
        ln -sf #{opt_share}/applications/org.aerogrid.Settings.desktop ~/.local/share/applications/
        ln -sf #{opt_share}/icons/hicolor/scalable/apps/aerogrid.svg ~/.local/share/icons/hicolor/scalable/apps/
        ln -sf #{opt_share}/icons/hicolor/256x256/apps/aerogrid.png ~/.local/share/icons/hicolor/256x256/apps/

      To enable the systemd user service:
        mkdir -p ~/.config/systemd/user
        ln -sf #{opt_share}/systemd/user/aerogrid.service ~/.config/systemd/user/aerogrid.service
        systemctl --user daemon-reload
        systemctl --user enable --now aerogrid.service
    EOS
  end

  test do
    assert_predicate bin/"aerogrid-settings", :executable?
    assert_match "aerogrid", shell_output("#{bin}/aerogrid --help")
    assert_match "aerogrid-daemon", shell_output("#{bin}/aerogrid-daemon --help")
  end
end
