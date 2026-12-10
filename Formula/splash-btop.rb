class SplashBtop < Formula
  desc "htop-style terminal monitor for the Splash harness"
  homepage "https://github.com/danastott/splash-btop"
  license "Apache-2.0"
  version "0.1.3"

  url "https://github.com/danastott/splash-btop/releases/download/v#{version}/splash-btop-#{version}-aarch64-apple-darwin.tar.gz"
  sha256 "72eaecb3e5d107b4d88ad4b52502851737d3a7a4db50b81edbfe5ad0bfb519a3"

  livecheck do
    url :url
    strategy :github_latest
  end

  depends_on arch: :arm64
  depends_on macos: :ventura

  def install
    bin.install "splash-btop"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/splash-btop --version")
  end
end
