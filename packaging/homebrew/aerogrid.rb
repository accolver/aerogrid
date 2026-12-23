cask "aerogrid" do
  version "0.3.0"
  sha256 :no_check

  url "https://github.com/accolver/aerogrid/releases/download/v#{version}/AeroGrid-#{version}-universal.dmg"
  name "AeroGrid"
  desc "Cross-platform AeroSpace-compatible tiling window manager"
  homepage "https://github.com/accolver/aerogrid"

  depends_on macos: ">= :ventura"

  app "AeroGrid.app"
  binary "#{appdir}/AeroGrid.app/Contents/MacOS/aerogrid"

  uninstall quit: "io.aerogrid.daemon"

  # Strictly state/cache paths only; never delete ~/.aerogrid.toml or ~/.config/aerogrid/.
  zap trash: [
    "~/Library/Application Support/io.aerogrid",
    "~/Library/Caches/io.aerogrid.daemon",
    "~/.local/state/aerogrid",
  ]
end
