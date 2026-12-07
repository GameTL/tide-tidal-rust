# Written by scripts/write-cask.sh on every release. Do not edit by hand.
cask "tide" do
  arch arm: "aarch64", intel: "x86_64"

  version "1.2.9"
  sha256 arm64_linux:  "d4a5deb58fdadc3618ecc0ed785df768bef5809d2fff65ab44b075ca47e10365",
         x86_64_linux: "afc522fd0054130999c82abb38e1ee69b53bdf272f116f89d49c5960bcd92feb"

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
