class Cones < Formula
  desc "A terminal workspace for coding agents"
  homepage "https://github.com/YuvalSarel1/cones"
  url "https://github.com/YuvalSarel1/cones/archive/refs/tags/v0.4.46.tar.gz"
  sha256 "a9e70fbaaecc959116d614a2d07a70873aba699370d83d6cc98ccdc9d9e6f866"
  license any_of: ["MIT", "Apache-2.0"]
  head "https://github.com/YuvalSarel1/cones.git", branch: "main"

  bottle do
    root_url "https://github.com/YuvalSarel1/cones/releases/download/v0.4.46"
    sha256 cellar: :any_skip_relocation, arm64_big_sur: "31c4e8b5713dc7a843e3dbf4e4cdbd60441eb870d3a3b0c418bd1ffd25a093e7"
  end

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_match "cones #{version}", shell_output("#{bin}/cones --version")
  end
end
