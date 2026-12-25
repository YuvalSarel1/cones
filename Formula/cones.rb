class Cones < Formula
  desc "A terminal workspace for coding agents"
  homepage "https://github.com/YuvalSarel1/cones"
  url "https://github.com/YuvalSarel1/cones/archive/refs/tags/v0.5.3.tar.gz"
  sha256 "eac7eabd974399427fa15912d77ddbed744ba1cc4b325972cd0468c2bf020861"
  license any_of: ["MIT", "Apache-2.0"]
  head "https://github.com/YuvalSarel1/cones.git", branch: "main"

  bottle do
    root_url "https://github.com/YuvalSarel1/cones/releases/download/v0.5.3"
    sha256 cellar: :any_skip_relocation, arm64_big_sur: "a186b7711ffc4ed1cc1c19fdd81c04a26d5a0bd92a0abc6b144282ea6859f556"
  end

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_match "cones #{version}", shell_output("#{bin}/cones --version")
  end
end
