# Written by scripts/write-cask.sh on every release. Do not edit by hand.
cask "tide" do
  arch arm: "aarch64", intel: "x86_64"

  version "1.2.13"
  sha256 arm64_linux:  "dd320ab88143fac3f21146ce6dbc66b23e5f3271596906db1e1be991bc122e69",
         x86_64_linux: "0b6025602c415e00db1e29f5602c891a956ab27ad8b4a28e14adaa828d6b3039"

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
