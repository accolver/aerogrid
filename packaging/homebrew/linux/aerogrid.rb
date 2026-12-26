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
    system "cargo", "build", "--release", "--locked", "--bin", "aerogrid-daemon", "--bin", "aerogrid"
    bin.install "target/release/aerogrid-daemon"
    bin.install "target/release/aerogrid"

    (share/"icons/hicolor/scalable/apps").install "docs/assets/aerogrid.svg"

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

      To enable the systemd user service:
        mkdir -p ~/.config/systemd/user
        ln -sf #{opt_share}/systemd/user/aerogrid.service ~/.config/systemd/user/aerogrid.service
        systemctl --user daemon-reload
        systemctl --user enable --now aerogrid.service
    EOS
  end

  test do
    assert_match "aerogrid", shell_output("#{bin}/aerogrid --help")
    assert_match "aerogrid-daemon", shell_output("#{bin}/aerogrid-daemon --help")
  end
end
