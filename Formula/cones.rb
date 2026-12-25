class Cones < Formula
  desc "A terminal workspace for coding agents"
  homepage "https://github.com/YuvalSarel1/cones"
  url "https://github.com/YuvalSarel1/cones/archive/refs/tags/v0.5.5.tar.gz"
  sha256 "7a6e4271e6f727cf7e062a68aa443611881ee0e01721a5b321d2b206aaa35162"
  license any_of: ["MIT", "Apache-2.0"]
  head "https://github.com/YuvalSarel1/cones.git", branch: "main"

  bottle do
    root_url "https://github.com/YuvalSarel1/cones/releases/download/v0.5.5"
    sha256 cellar: :any_skip_relocation, arm64_big_sur: "2039ed4da673923ffec18a6a4fef2fc84d2664e87556c22f57f58f42e4fe1bde"
  end

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_match "cones #{version}", shell_output("#{bin}/cones --version")
  end
end
