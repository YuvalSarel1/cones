class Cones < Formula
  desc "A terminal workspace for coding agents"
  homepage "https://github.com/YuvalSarel1/cones"
  url "https://github.com/YuvalSarel1/cones/archive/refs/tags/v0.5.7.tar.gz"
  sha256 "ec7eea3f6e11ac8ecabbd53f0bcb234ce7b3f03c6fa429142ef39c7586c3ce0b"
  license any_of: ["MIT", "Apache-2.0"]
  head "https://github.com/YuvalSarel1/cones.git", branch: "main"

  bottle do
    root_url "https://github.com/YuvalSarel1/cones/releases/download/v0.5.7"
    sha256 cellar: :any_skip_relocation, arm64_big_sur: "647b38688290797fcb25f4f7ed2d85c9cd71caef4578e3877bf040c98e060c54"
  end

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_match "cones #{version}", shell_output("#{bin}/cones --version")
  end
end
