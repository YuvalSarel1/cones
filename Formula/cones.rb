class Cones < Formula
  desc "A terminal workspace for coding agents"
  homepage "https://github.com/YuvalSarel1/cones"
  url "https://github.com/YuvalSarel1/cones/archive/refs/tags/v0.5.12.tar.gz"
  sha256 "3e0ae42d43c491ccd51ee80b2e747018a0bbcb818c72247f0aaa0312a21bde6b"
  license any_of: ["MIT", "Apache-2.0"]
  head "https://github.com/YuvalSarel1/cones.git", branch: "main"

  bottle do
    root_url "https://github.com/YuvalSarel1/cones/releases/download/v0.5.12"
    sha256 cellar: :any_skip_relocation, arm64_big_sur: "de610dfc1b8ae1f28f30c0f5258e3b722b5d730637ed623537a31e1f6ed89055"
  end

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_match "cones #{version}", shell_output("#{bin}/cones --version")
  end
end
