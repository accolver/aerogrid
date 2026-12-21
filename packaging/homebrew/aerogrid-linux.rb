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
    system "cargo", "build", "--release", "--locked", "--bin", "aerospaced", "--bin", "aerospace"
    bin.install "target/release/aerospaced"
    bin.install "target/release/aerospace"

    service_template = (buildpath/"packaging/linux/aerospace-rs-user.service.in").read
    (share/"systemd/user").mkpath
    (share/"systemd/user/aerospace-rs.service").write(
      service_template.gsub("@BINDIR@", opt_bin.to_s),
    )
  end

  def caveats
    <<~EOS
      On KDE Plasma 6 (including Bazzite) or GNOME Wayland, install the compositor bridge:
        aerospace install-bridge auto

      To enable the systemd user service:
        mkdir -p ~/.config/systemd/user
        ln -sf #{opt_share}/systemd/user/aerospace-rs.service ~/.config/systemd/user/aerospace-rs.service
        systemctl --user daemon-reload
        systemctl --user enable --now aerospace-rs.service
    EOS
  end

  test do
    assert_match "aerospace", shell_output("#{bin}/aerospace --help")
    assert_match "aerospaced", shell_output("#{bin}/aerospaced --help")
  end
end
