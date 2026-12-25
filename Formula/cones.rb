class Cones < Formula
  desc "A terminal workspace for coding agents"
  homepage "https://github.com/YuvalSarel1/cones"
  url "https://github.com/YuvalSarel1/cones/archive/refs/tags/v0.5.9.tar.gz"
  sha256 "f645e39bf70289b9b523dd5728cd01d94511b8ecb692373fe08f085f2709b74f"
  license any_of: ["MIT", "Apache-2.0"]
  head "https://github.com/YuvalSarel1/cones.git", branch: "main"

  bottle do
    root_url "https://github.com/YuvalSarel1/cones/releases/download/v0.5.9"
    sha256 cellar: :any_skip_relocation, arm64_big_sur: "231c4dd9757cabfb9e3d4e1ddb5a324cb0dbbe6044fad0ee9bc3530ca5aa0b20"
  end

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_match "cones #{version}", shell_output("#{bin}/cones --version")
  end
end
