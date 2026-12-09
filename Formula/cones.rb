class Cones < Formula
  desc "A terminal workspace for coding agents"
  homepage "https://github.com/YuvalSarel1/cones"
  url "https://github.com/YuvalSarel1/cones/archive/refs/tags/v0.4.43.tar.gz"
  sha256 "cb59be27ed79429f749e031880783de04b80b778f414989a3368087780f9cf9f"
  license any_of: ["MIT", "Apache-2.0"]
  head "https://github.com/YuvalSarel1/cones.git", branch: "main"

  bottle do
    root_url "https://github.com/YuvalSarel1/cones/releases/download/v0.4.43"
    sha256 cellar: :any_skip_relocation, arm64_big_sur: "9c8a8c43192a63ec499055cc3c8df929e4dd9759938d31719fd0a6279a6d947b"
  end

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_match "cones #{version}", shell_output("#{bin}/cones --version")
  end
end
