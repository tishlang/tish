# typed: false
# frozen_string_literal: true

class Tish < Formula
  desc "Tish - minimal TS/JS-compatible language. Run, REPL, compile to native."
  homepage "https://github.com/tishlang/tish"
  version "4.3.1"
  license "MIT"

  depends_on "tish-bindgen"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/tishlang/tish/releases/download/v4.3.1/tish-darwin-arm64"
      sha256 "91a9aa25cba780ab6207136e0a6636d1226c0fb4664212e5a90740616c7d92ea"

      def install
        bin.install "tish-darwin-arm64" => "tish"
      end
    end
    if Hardware::CPU.intel?
      url "https://github.com/tishlang/tish/releases/download/v4.3.1/tish-darwin-x64"
      sha256 "eed24c40ce4b76410c9a56cfe05b6f6375b039cc17c5621629096200d39fa572"

      def install
        bin.install "tish-darwin-x64" => "tish"
      end
    end
  end

  on_linux do
    if Hardware::CPU.arm?
      url "https://github.com/tishlang/tish/releases/download/v4.3.1/tish-linux-arm64"
      sha256 "3b5b1563be189d7665e1271028738f3e6108d9796ab124da3e79c652840de245"

      def install
        bin.install "tish-linux-arm64" => "tish"
      end
    end
    if Hardware::CPU.intel?
      url "https://github.com/tishlang/tish/releases/download/v4.3.1/tish-linux-x64"
      sha256 "e8b8a356121dd8e5cb28ae94bd6d6e8c31a3c0ab28afbaed4ceb1dae953fef61"

      def install
        bin.install "tish-linux-x64" => "tish"
      end
    end
  end

  test do
    assert_match(/^\d+\.\d+\.\d+/, shell_output("#{bin}/tish --version"))
  end
end
