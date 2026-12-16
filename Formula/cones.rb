class Cones < Formula
  desc "A terminal workspace for coding agents"
  homepage "https://github.com/YuvalSarel1/cones"
  url "https://github.com/YuvalSarel1/cones/archive/refs/tags/v0.4.48.tar.gz"
  sha256 "5f375cad2fe822cbf59fcdd29cc1a7f7fb2480bc9156f03c7c231bd1dc5b0aa4"
  license any_of: ["MIT", "Apache-2.0"]
  head "https://github.com/YuvalSarel1/cones.git", branch: "main"

  bottle do
    root_url "https://github.com/YuvalSarel1/cones/releases/download/v0.4.48"
    sha256 cellar: :any_skip_relocation, arm64_big_sur: "e9b40c56da18bd7903b9685c79dc9deec28db9957fe0fe3af32026fc97567677"
  end

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_match "cones #{version}", shell_output("#{bin}/cones --version")
  end
end
