class Cones < Formula
  desc "A terminal workspace for coding agents"
  homepage "https://github.com/YuvalSarel1/cones"
  url "https://github.com/YuvalSarel1/cones/archive/refs/tags/v0.5.10.tar.gz"
  sha256 "db1c028ec6efa31841e8c383136bc0a48d5ecdbd4126fc79e43cb067bbfac709"
  license any_of: ["MIT", "Apache-2.0"]
  head "https://github.com/YuvalSarel1/cones.git", branch: "main"

  bottle do
    root_url "https://github.com/YuvalSarel1/cones/releases/download/v0.5.10"
    sha256 cellar: :any_skip_relocation, arm64_big_sur: "dba667980d8b04bc70ee358c09ede5554960f101668d55d71a7777d4a4286de8"
  end

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_match "cones #{version}", shell_output("#{bin}/cones --version")
  end
end
