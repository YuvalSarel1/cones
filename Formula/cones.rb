class Cones < Formula
  desc "A terminal workspace for coding agents"
  homepage "https://github.com/YuvalSarel1/cones"
  url "https://github.com/YuvalSarel1/cones/archive/refs/tags/v0.5.0.tar.gz"
  sha256 "2c36d5b024c51bb8c8afe2017cade687fa2a4d75ff1fc1007451e0bb2c3c113a"
  license any_of: ["MIT", "Apache-2.0"]
  head "https://github.com/YuvalSarel1/cones.git", branch: "main"

  bottle do
    root_url "https://github.com/YuvalSarel1/cones/releases/download/v0.5.0"
    sha256 cellar: :any_skip_relocation, arm64_big_sur: "7e4a96ca9c21ed5996bdd1f36fee24293b57fd500347dd152b29c2cb7e3470e3"
  end

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_match "cones #{version}", shell_output("#{bin}/cones --version")
  end
end
