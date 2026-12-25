class Cones < Formula
  desc "A terminal workspace for coding agents"
  homepage "https://github.com/YuvalSarel1/cones"
  url "https://github.com/YuvalSarel1/cones/archive/refs/tags/v0.5.6.tar.gz"
  sha256 "70bde65fed34cb2844ec54d81a5c6f2ffd5b5834d20136846156722afb6aa45e"
  license any_of: ["MIT", "Apache-2.0"]
  head "https://github.com/YuvalSarel1/cones.git", branch: "main"

  bottle do
    root_url "https://github.com/YuvalSarel1/cones/releases/download/v0.5.6"
    sha256 cellar: :any_skip_relocation, arm64_big_sur: "a3d5eac778ba348f682bfb50bab074a6c8ad1d7a0cf5b4a648771eb3545c6a39"
  end

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_match "cones #{version}", shell_output("#{bin}/cones --version")
  end
end
