class Cones < Formula
  desc "A terminal workspace for coding agents"
  homepage "https://github.com/YuvalSarel1/cones"
  url "https://github.com/YuvalSarel1/cones/archive/refs/tags/v0.5.1.tar.gz"
  sha256 "730d39815ca7afd4df45333042efddedd141457d2706c8e9bd3d74119b7c8fc8"
  license any_of: ["MIT", "Apache-2.0"]
  head "https://github.com/YuvalSarel1/cones.git", branch: "main"

  bottle do
    root_url "https://github.com/YuvalSarel1/cones/releases/download/v0.5.1"
    sha256 cellar: :any_skip_relocation, arm64_big_sur: "50de288afe09205013ee852d730172ada7dd82d28bef17def63afb6d7b8d5939"
  end

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_match "cones #{version}", shell_output("#{bin}/cones --version")
  end
end
