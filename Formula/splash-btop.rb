class SplashBtop < Formula
  desc "htop-style terminal monitor for the Splash harness"
  homepage "https://github.com/danastott/splash-btop"
  license "Apache-2.0"
  version "0.6.6"

  url "https://github.com/danastott/splash-btop/releases/download/v#{version}/splash-btop-#{version}-aarch64-apple-darwin.tar.gz"
  sha256 "53af83a7f4a439bd86f15d4eb67dd1ba5df024ab811152fefaf5626bb060982c"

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
