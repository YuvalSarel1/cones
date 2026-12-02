class Cones < Formula
  desc "A terminal workspace for coding agents"
  homepage "https://github.com/YuvalSarel1/cones"
  url "https://github.com/YuvalSarel1/cones/archive/refs/tags/v0.4.40.tar.gz"
  sha256 "f35a77e2e4e82c9c90bcfba7e5b0a7972b8d7b059dcc396a2f367b7da32ee380"
  license any_of: ["MIT", "Apache-2.0"]
  head "https://github.com/YuvalSarel1/cones.git", branch: "main"

  bottle do
    root_url "https://github.com/YuvalSarel1/cones/releases/download/v0.4.40"
    sha256 cellar: :any_skip_relocation, arm64_big_sur: "a1c087c1223e29062216d49a49d70be7266d1a956f4dd539b01edf7dae2fe527"
  end

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_match "cones #{version}", shell_output("#{bin}/cones --version")
  end
end
