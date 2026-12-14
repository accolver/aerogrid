cask "aerogrid" do
  version "0.3.0"
  sha256 :no_check

  url "https://github.com/accolver/aerogrid/releases/download/v#{version}/AeroGrid-#{version}-universal.dmg"
  name "AeroGrid"
  desc "Cross-platform AeroSpace-compatible tiling window manager"
  homepage "https://github.com/accolver/aerogrid"

  depends_on macos: ">= :ventura"

  app "AeroSpaceRS.app"
  binary "#{appdir}/AeroSpaceRS.app/Contents/MacOS/aerospace"

  uninstall quit: "io.aerospace-rs.daemon"

  # Strictly state/cache paths only; never delete ~/.aerospace.toml or ~/.config/aerospace/.
  zap trash: [
    "~/Library/Application Support/io.aerospace-rs",
    "~/Library/Caches/io.aerospace-rs.daemon",
    "~/.local/state/aerospace-rs",
  ]
end
