class Cones < Formula
  desc "A terminal workspace for coding agents"
  homepage "https://github.com/YuvalSarel1/cones"
  url "https://github.com/YuvalSarel1/cones/archive/refs/tags/v0.4.50.tar.gz"
  sha256 "2527eff5eaef6509eeb4b092e78ea85aa07fc1b35a4451331de7213555229e00"
  license any_of: ["MIT", "Apache-2.0"]
  head "https://github.com/YuvalSarel1/cones.git", branch: "main"

  bottle do
    root_url "https://github.com/YuvalSarel1/cones/releases/download/v0.4.50"
    sha256 cellar: :any_skip_relocation, arm64_big_sur: "a5b48bb08b90d0f512288d58946a0077af8c0c4960a8f5f61199684b3f5bff36"
  end

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_match "cones #{version}", shell_output("#{bin}/cones --version")
  end
end
