# typed: false
# frozen_string_literal: true

class TishBindgen < Formula
  desc "CLI to generate Rust glue for Tish cargo: imports (tishlang-cargo-bindgen)"
  homepage "https://github.com/tishlang/tish"
  version "4.3.1"
  license "MIT"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/tishlang/tish/releases/download/v4.3.1/tish-bindgen-darwin-arm64"
      sha256 "77462bdda0f7962511f89a843002af367d70b2b74f5cbd32b947aeb9a4a07dc9"

      def install
        bin.install "tish-bindgen-darwin-arm64" => "tish-bindgen"
      end
    end
    if Hardware::CPU.intel?
      url "https://github.com/tishlang/tish/releases/download/v4.3.1/tish-bindgen-darwin-x64"
      sha256 "8b7ed77d291f8feb9e69f57ffd5c0f7f97a6e81fdcccfb14af92720619975d9e"

      def install
        bin.install "tish-bindgen-darwin-x64" => "tish-bindgen"
      end
    end
  end

  on_linux do
    if Hardware::CPU.arm?
      url "https://github.com/tishlang/tish/releases/download/v4.3.1/tish-bindgen-linux-arm64"
      sha256 "8bfb8488ac3437378ad88c8d98302516b9b8b2e96ab94b6fd8832664b60e811b"

      def install
        bin.install "tish-bindgen-linux-arm64" => "tish-bindgen"
      end
    end
    if Hardware::CPU.intel?
      url "https://github.com/tishlang/tish/releases/download/v4.3.1/tish-bindgen-linux-x64"
      sha256 "db459c6a196f3a0efad1d5e770fb41100f92528a46f77b5480544e97dedebca1"

      def install
        bin.install "tish-bindgen-linux-x64" => "tish-bindgen"
      end
    end
  end

  test do
    assert_match(/tishlang-cargo-bindgen/, shell_output("#{bin}/tish-bindgen --help"))
  end
end
