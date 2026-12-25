class Cones < Formula
  desc "A terminal workspace for coding agents"
  homepage "https://github.com/YuvalSarel1/cones"
  url "https://github.com/YuvalSarel1/cones/archive/refs/tags/v0.5.8.tar.gz"
  sha256 "d8c5874fac471c7c600670f19f0a1661769f686c3665e89a2e12e8f6e413e915"
  license any_of: ["MIT", "Apache-2.0"]
  head "https://github.com/YuvalSarel1/cones.git", branch: "main"

  bottle do
    root_url "https://github.com/YuvalSarel1/cones/releases/download/v0.5.8"
    sha256 cellar: :any_skip_relocation, arm64_big_sur: "a00d3fa691f24babd57fbb7126d21aad2eecced83965c8c62bb82a6f89ef5d47"
  end

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_match "cones #{version}", shell_output("#{bin}/cones --version")
  end
end
