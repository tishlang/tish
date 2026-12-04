# typed: false
# frozen_string_literal: true

class Tish < Formula
  desc "Tish - minimal TS/JS-compatible language. Run, REPL, compile to native."
  homepage "https://github.com/tishlang/tish"
  version "4.3.0"
  license "MIT"

  depends_on "tish-bindgen"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/tishlang/tish/releases/download/v4.3.0/tish-darwin-arm64"
      sha256 "0aaf6a77e628efee866ca6955b41f625f1d45f898876efc00f91248388e268ff"

      def install
        bin.install "tish-darwin-arm64" => "tish"
      end
    end
    if Hardware::CPU.intel?
      url "https://github.com/tishlang/tish/releases/download/v4.3.0/tish-darwin-x64"
      sha256 "4b99ea12eb455818a2298c13d45fde5e168f89990ff33598dcd6baa4543b85da"

      def install
        bin.install "tish-darwin-x64" => "tish"
      end
    end
  end

  on_linux do
    if Hardware::CPU.arm?
      url "https://github.com/tishlang/tish/releases/download/v4.3.0/tish-linux-arm64"
      sha256 "df0dcf0d60fd809c4f89cff56221b8f242a677bad927f2e4b64d5d41b8d3d542"

      def install
        bin.install "tish-linux-arm64" => "tish"
      end
    end
    if Hardware::CPU.intel?
      url "https://github.com/tishlang/tish/releases/download/v4.3.0/tish-linux-x64"
      sha256 "a455a32d7c7d677ad8e5e82bdd03d43750cada988bcce18c263c784dcf7550f8"

      def install
        bin.install "tish-linux-x64" => "tish"
      end
    end
  end

  test do
    assert_match(/^\d+\.\d+\.\d+/, shell_output("#{bin}/tish --version"))
  end
end
