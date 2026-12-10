class Cones < Formula
  desc "A terminal workspace for coding agents"
  homepage "https://github.com/YuvalSarel1/cones"
  url "https://github.com/YuvalSarel1/cones/archive/refs/tags/v0.4.44.tar.gz"
  sha256 "8052e78d19b42c5516163859c62510d167a3a346293cb1e2953441b075eb4600"
  license any_of: ["MIT", "Apache-2.0"]
  head "https://github.com/YuvalSarel1/cones.git", branch: "main"

  bottle do
    root_url "https://github.com/YuvalSarel1/cones/releases/download/v0.4.44"
    sha256 cellar: :any_skip_relocation, arm64_big_sur: "5e074e30a6b3b7ddf23b698a749cb1dd50913bb8f331630cdd34fd7f77298261"
  end

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_match "cones #{version}", shell_output("#{bin}/cones --version")
  end
end
