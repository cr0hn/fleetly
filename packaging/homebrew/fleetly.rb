# Template for the tap cr0hn/homebrew-tap. scripts/release.sh fills the @...@ placeholders
# and writes the result to dist/fleetly.rb; copy that file to Formula/fleetly.rb in the tap.
class Fleetly < Formula
  desc "Coding agents send each other tasks that wake the chosen session"
  homepage "https://github.com/cr0hn/fleetly"
  license any_of: ["MIT", "Apache-2.0"]

  on_macos do
    on_arm do
      url "https://github.com/cr0hn/fleetly/releases/download/v@VERSION@/fleetly-@VERSION@-aarch64-apple-darwin.tar.gz"
      sha256 "@SHA_AARCH64_APPLE_DARWIN@"
    end
    on_intel do
      url "https://github.com/cr0hn/fleetly/releases/download/v@VERSION@/fleetly-@VERSION@-x86_64-apple-darwin.tar.gz"
      sha256 "@SHA_X86_64_APPLE_DARWIN@"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/cr0hn/fleetly/releases/download/v@VERSION@/fleetly-@VERSION@-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "@SHA_AARCH64_UNKNOWN_LINUX_GNU@"
    end
    on_intel do
      url "https://github.com/cr0hn/fleetly/releases/download/v@VERSION@/fleetly-@VERSION@-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "@SHA_X86_64_UNKNOWN_LINUX_GNU@"
    end
  end

  def install
    bin.install "fleetly"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/fleetly --version")
  end
end
