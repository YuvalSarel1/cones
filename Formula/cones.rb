class Cones < Formula
  desc "A terminal workspace for coding agents"
  homepage "https://github.com/YuvalSarel1/cones"
  url "https://github.com/YuvalSarel1/cones/archive/refs/tags/v0.4.42.tar.gz"
  sha256 "7a48299dd7d1680b8bdb2f4e64f77fc72249ca50689b45c0d7c8764728280a9f"
  license any_of: ["MIT", "Apache-2.0"]
  head "https://github.com/YuvalSarel1/cones.git", branch: "main"

  bottle do
    root_url "https://github.com/YuvalSarel1/cones/releases/download/v0.4.42"
    sha256 cellar: :any_skip_relocation, arm64_big_sur: "fd67caf5a0167dcc83b6069d3d775a3b85df11698f435d5df0d092da5bed42c0"
  end

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_match "cones #{version}", shell_output("#{bin}/cones --version")
  end
end
