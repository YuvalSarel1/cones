class Cones < Formula
  desc "A terminal workspace for coding agents"
  homepage "https://github.com/YuvalSarel1/cones"
  url "https://github.com/YuvalSarel1/cones/archive/refs/tags/v0.4.41.tar.gz"
  sha256 "f2111a8d0c2ca29d2d1a05db4b1f61b433deaa92821a11b6a1c7934f9802469d"
  license any_of: ["MIT", "Apache-2.0"]
  head "https://github.com/YuvalSarel1/cones.git", branch: "main"

  bottle do
    root_url "https://github.com/YuvalSarel1/cones/releases/download/v0.4.41"
    sha256 cellar: :any_skip_relocation, arm64_big_sur: "24e283dbb4f72eb28109db4d2d68901b2286816411cc3ddfd6725c5b32d29d89"
  end

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_match "cones #{version}", shell_output("#{bin}/cones --version")
  end
end
