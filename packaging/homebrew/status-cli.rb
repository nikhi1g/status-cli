# Template: the checksums are placeholders, which scripts/update-formula.sh fills in for each release.
# The usable formula is the one in the tap, nikhi1g/homebrew-tap.
class StatusCli < Formula
  desc "Fast directory, Git and worktree status with a live view"
  homepage "https://github.com/nikhi1g/status-cli"
  license "MIT"

  head do
    url "https://github.com/nikhi1g/status-cli.git", branch: "main"

    depends_on "rust" => :build
  end

  on_macos do
    on_arm do
      url "https://github.com/nikhi1g/status-cli/releases/download/v0.1.0/status-0.1.0-aarch64-apple-darwin.tar.gz"
      sha256 "0000000000000000000000000000000000000000000000000000000000000000"
    end
    on_intel do
      url "https://github.com/nikhi1g/status-cli/releases/download/v0.1.0/status-0.1.0-x86_64-apple-darwin.tar.gz"
      sha256 "0000000000000000000000000000000000000000000000000000000000000000"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/nikhi1g/status-cli/releases/download/v0.1.0/status-0.1.0-aarch64-unknown-linux-musl.tar.gz"
      sha256 "0000000000000000000000000000000000000000000000000000000000000000"
    end
    on_intel do
      url "https://github.com/nikhi1g/status-cli/releases/download/v0.1.0/status-0.1.0-x86_64-unknown-linux-musl.tar.gz"
      sha256 "0000000000000000000000000000000000000000000000000000000000000000"
    end
  end

  def install
    if build.head?
      system "cargo", "install", *std_cargo_args
    else
      bin.install "status"
    end
    bin.install_symlink "status" => "st" unless other_st?
  end

  # Other formulae (st, schemathesis) install bin/st too, and they keep it.
  def other_st?
    st = HOMEBREW_PREFIX/"bin/st"
    st.exist? && st.realpath.to_s.exclude?("/#{name}/")
  end

  def caveats
    return unless other_st?

    <<~EOS
      Another formula already provides `st`, so only `status` was installed.
      For the short name, add this to your shell profile:
        alias st=status
    EOS
  end

  test do
    assert_match "status #{version}", shell_output("#{bin}/status --version") unless build.head?

    system "git", "-c", "init.defaultBranch=trunk", "init"
    (testpath/"hello.txt").write "one\ntwo\n"
    output = shell_output("#{bin}/status --links never")
    assert_match "trunk", output
    assert_match(/^untracked .*hello\.txt\s+2 lines/, output)
  end
end
