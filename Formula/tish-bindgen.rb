# typed: false
# frozen_string_literal: true

class TishBindgen < Formula
  desc "CLI to generate Rust glue for Tish cargo: imports (tishlang-cargo-bindgen)"
  homepage "https://github.com/tishlang/tish"
  version "4.3.0"
  license "MIT"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/tishlang/tish/releases/download/v4.3.0/tish-bindgen-darwin-arm64"
      sha256 "e7de85d15d30c9149600bbf277e5be9fc52e2aa56286fcf1b9874458ebdc38af"

      def install
        bin.install "tish-bindgen-darwin-arm64" => "tish-bindgen"
      end
    end
    if Hardware::CPU.intel?
      url "https://github.com/tishlang/tish/releases/download/v4.3.0/tish-bindgen-darwin-x64"
      sha256 "3474d3914dd0b274b92e239af1f2bd921991e5d6c17719a6e4949d825ad18224"

      def install
        bin.install "tish-bindgen-darwin-x64" => "tish-bindgen"
      end
    end
  end

  on_linux do
    if Hardware::CPU.arm?
      url "https://github.com/tishlang/tish/releases/download/v4.3.0/tish-bindgen-linux-arm64"
      sha256 "37588dc3b3237d2275d96ca729f12a3803a51102e949f51a9e5250ee8db7354a"

      def install
        bin.install "tish-bindgen-linux-arm64" => "tish-bindgen"
      end
    end
    if Hardware::CPU.intel?
      url "https://github.com/tishlang/tish/releases/download/v4.3.0/tish-bindgen-linux-x64"
      sha256 "d3b9e0e0c3c55a49d37bc62c86d3d3163a91e5f48805d6542ab1cdc825c42921"

      def install
        bin.install "tish-bindgen-linux-x64" => "tish-bindgen"
      end
    end
  end

  test do
    assert_match(/tishlang-cargo-bindgen/, shell_output("#{bin}/tish-bindgen --help"))
  end
end
