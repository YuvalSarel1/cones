class Cones < Formula
  desc "A terminal workspace for coding agents"
  homepage "https://github.com/YuvalSarel1/cones"
  url "https://github.com/YuvalSarel1/cones/archive/refs/tags/v0.4.47.tar.gz"
  sha256 "626cae1d2e555478da444eb42405cd5c078d1d6a6642772b6ccb03981bf13b83"
  license any_of: ["MIT", "Apache-2.0"]
  head "https://github.com/YuvalSarel1/cones.git", branch: "main"

  bottle do
    root_url "https://github.com/YuvalSarel1/cones/releases/download/v0.4.47"
    sha256 cellar: :any_skip_relocation, arm64_big_sur: "06da74b6a78786f80aa7276296a4a9626774199ee51b21643240c9729b56838a"
  end

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_match "cones #{version}", shell_output("#{bin}/cones --version")
  end
end
