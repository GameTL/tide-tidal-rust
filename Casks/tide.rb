# Written by scripts/write-cask.sh on every release. Do not edit by hand.
cask "tide" do
  arch arm: "aarch64", intel: "x86_64"

  version "1.2.12"
  sha256 arm64_linux:  "b829056dfe0ebec15b540d785d01e9555888333c5e0678191f801f6b13502396",
         x86_64_linux: "397e878d2aed2e4bd6f25d76fe9f6d6e1a59bf7b370f3ab6393b7eaeaffc2c1f"

  url "https://github.com/GameTL/tide-tidal-rust/releases/download/v#{version}/TIDE-#{version}-linux-#{arch}.tar.gz"
  name "TIDE"
  desc "Native TIDAL desktop app with bit-perfect playback and parametric EQ"
  homepage "https://gametl.github.io/tide-tidal-rust/"

  depends_on linux: :any

  binary "TIDE", target: "tide"
  artifact "tide.png", target: "#{Dir.home}/.local/share/icons/tide.png"

  # The app menu entry (GNOME, KDE): written here because it needs the
  # absolute path of this Homebrew prefix.
  postflight_steps do
    mkdir_p ".local/share/applications", base: :home
    write_file ".local/share/applications/tide.desktop", <<~DESKTOP, base: :home
      [Desktop Entry]
      Type=Application
      Name=TIDE
      Comment=Native TIDAL desktop app
      Exec=#{HOMEBREW_PREFIX}/bin/tide
      Icon=#{Dir.home}/.local/share/icons/tide.png
      Categories=AudioVideo;Audio;Player;
      Terminal=false
    DESKTOP
  end

  uninstall_postflight_steps do
    remove ".local/share/applications/tide.desktop", base: :home
  end

  zap trash: [
    "~/.cache/tidal-rust",
    "~/.local/share/tidal-rust",
  ]
end
