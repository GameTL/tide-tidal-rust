# Written by scripts/write-cask.sh on every release. Do not edit by hand.
cask "tide" do
  arch arm: "aarch64", intel: "x86_64"

  version "1.2.11"
  sha256 arm64_linux:  "6b4af05bd36108e0458e17755615ebd7211115830220ebe839966b1e6ead56d8",
         x86_64_linux: "04a4981eb5564428adb772c623f13bdaff7c337f0efb5e7c6eb911d966ac01eb"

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
