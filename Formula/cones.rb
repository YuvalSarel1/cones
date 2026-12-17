class Cones < Formula
  desc "A terminal workspace for coding agents"
  homepage "https://github.com/YuvalSarel1/cones"
  url "https://github.com/YuvalSarel1/cones/archive/refs/tags/v0.4.49.tar.gz"
  sha256 "d6820807dc80451220ac7deff60ae1d7c70c37b7388ad58ecef81119304c0bb9"
  license any_of: ["MIT", "Apache-2.0"]
  head "https://github.com/YuvalSarel1/cones.git", branch: "main"

  bottle do
    root_url "https://github.com/YuvalSarel1/cones/releases/download/v0.4.49"
    sha256 cellar: :any_skip_relocation, arm64_big_sur: "a55fe8bb4c555d5423f31130bd3b7435574a650b57c8405a551540800828d68a"
  end

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_match "cones #{version}", shell_output("#{bin}/cones --version")
  end
end
