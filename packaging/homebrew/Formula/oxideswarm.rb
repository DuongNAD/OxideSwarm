class Oxideswarm < Formula
  desc "Zero-broker distributed compute grid and agent mesh written in Rust"
  homepage "https://github.com/DuongNAD/OxideSwarm"
  version "0.4.6"
  license any_of: ["MIT", "Apache-2.0"]

  on_macos do
    on_arm do
      url "https://github.com/DuongNAD/OxideSwarm/releases/download/v#{version}/oxideswarm-#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "48dd4aca467505fc97cd6979b2b150ade36adef03cb990e75bfa8497f44dfa89"
    end

    on_intel do
      url "https://github.com/DuongNAD/OxideSwarm/releases/download/v#{version}/oxideswarm-#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "f3b5eaf7d395d4ddbea343262024931ca6d92d2370180f2e54ea5b1888cd0550"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/DuongNAD/OxideSwarm/releases/download/v#{version}/oxideswarm-#{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "a61edc448d168786e219f80b968304843c2fc4478c000a8f0d82b868218d12bd"
    end
  end

  def install
    bin.install "oxideswarm", "rusty-grid", "ox-mode"
    doc.install "README.md", "LICENSE-MIT", "LICENSE-APACHE"
    pkgshare.install "scripts" if File.directory?("scripts")
  end

  def caveats
    <<~EOS
      No cluster secret is packaged. Before joining or starting a grid, generate one on the master:
        oxideswarm secret generate
      Or copy the master's secret file into ~/.oxideswarm/cluster.secret (mode 0600).

      Release binaries are currently unsigned and unnotarized (ECO-5 signing is an owner step).
      For hardware GPU (gpu-wgpu) support, download the `-gpu` release archive or run `scripts/install.sh --gpu`.

      Quick start:
        oxideswarm master --listen 127.0.0.1:8088
        oxideswarm worker --master 127.0.0.1:8088
        oxideswarm doctor
    EOS
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/oxideswarm --version")
    assert_match version.to_s, shell_output("#{bin}/rusty-grid --version")
    assert_match "Usage:", shell_output("#{bin}/ox-mode --help")
  end
end
