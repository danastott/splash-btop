class SplashBtop < Formula
  desc "htop-style terminal monitor for the Splash harness"
  homepage "https://github.com/danastott/splash-btop"
  license "Apache-2.0"
  version "0.6.0"

  url "https://github.com/danastott/splash-btop/releases/download/v#{version}/splash-btop-#{version}-aarch64-apple-darwin.tar.gz"
  sha256 "37a7fa6b727dc4b6f813c8d21b2eb48c97428f5dd031c56cb7aeffbbe02028fd"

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
