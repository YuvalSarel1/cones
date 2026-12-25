class Cones < Formula
  desc "A terminal workspace for coding agents"
  homepage "https://github.com/YuvalSarel1/cones"
  url "https://github.com/YuvalSarel1/cones/archive/refs/tags/v0.5.2.tar.gz"
  sha256 "4dd5c23b23fed69581246a56242d0701c58583c67310d4bd0ac0a38def8a1a17"
  license any_of: ["MIT", "Apache-2.0"]
  head "https://github.com/YuvalSarel1/cones.git", branch: "main"

  bottle do
    root_url "https://github.com/YuvalSarel1/cones/releases/download/v0.5.2"
    sha256 cellar: :any_skip_relocation, arm64_big_sur: "7129dc365567ff779c995674451f2f774976316400391a4b7cff9f3cfef118ae"
  end

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_match "cones #{version}", shell_output("#{bin}/cones --version")
  end
end
