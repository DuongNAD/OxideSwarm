#!/usr/bin/env bash
# ==============================================================================
# scripts/mode.sh — OxideSwarm Workflow Modes & Automation Presets Runner
#
# Provides 4 productivity modes for developing, verifying, and testing OxideSwarm:
#   1. test     — Unit testing, Clippy linting, Code format, Flaky test detection
#   2. dev      — Fast incremental check, Local Dev Cluster (Master + 2 Workers), Health status
#   3. doc      — Markdown spec verification, Architecture export, Rustdoc build
#   4. research — Hardware resource profiling, Micro-benchmarks, Distributed workload
#
# Usage:
#   ./scripts/mode.sh [test|dev|doc|research] [action] [options]
#   ./scripts/mode.sh                   # Launches interactive terminal menu
# ==============================================================================

set -euo pipefail

# ANSI color codes
CLR_RESET='\033[0m'
CLR_BOLD='\033[1m'
CLR_DIM='\033[2m'
CLR_CYAN='\033[0;36m'
CLR_GREEN='\033[0;32m'
CLR_YELLOW='\033[1;33m'
CLR_RED='\033[0;31m'
CLR_MAGENTA='\033[0;35m'

SOURCE="${BASH_SOURCE[0]}"
_HOPS=0
while [ -h "$SOURCE" ]; do
    _HOPS=$((_HOPS + 1))
    if [ "$_HOPS" -gt 40 ]; then
        echo -e "${CLR_RED}Error: Symlink loop while resolving script path.${CLR_RESET}" >&2
        exit 1
    fi
    DIR="$(cd -P "$(dirname "$SOURCE")" && pwd)"
    SOURCE="$(readlink "$SOURCE")"
    [[ $SOURCE != /* ]] && SOURCE="$DIR/$SOURCE"
done
SCRIPT_DIR="$(cd -P "$(dirname "$SOURCE")" && pwd)"
ROOT_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
cd "${ROOT_DIR}"

IS_JSON=false
for arg in ${1+"$@"}; do
    if [[ "$arg" == "--json" || "$arg" == "-j" ]]; then
        IS_JSON=true
        break
    fi
done

log_header() {
    if [[ "${IS_JSON}" == "true" ]]; then return 0; fi
    echo -e "\n${CLR_BOLD}${CLR_CYAN}================================================================================${CLR_RESET}"
    echo -e "${CLR_BOLD}  $*${CLR_RESET}"
    echo -e "${CLR_BOLD}${CLR_CYAN}================================================================================${CLR_RESET}"
}

log_step() {
    if [[ "${IS_JSON}" == "true" ]]; then return 0; fi
    echo -e "  ${CLR_BOLD}${CLR_CYAN}●${CLR_RESET} $*"
}
log_pass() {
    if [[ "${IS_JSON}" == "true" ]]; then return 0; fi
    echo -e "  ${CLR_BOLD}${CLR_GREEN}[PASS]${CLR_RESET} $*"
}
log_fail() { echo -e "  ${CLR_BOLD}${CLR_RED}[FAIL]${CLR_RESET} $*" >&2; }
log_info() {
    if [[ "${IS_JSON}" == "true" ]]; then return 0; fi
    echo -e "  ${CLR_DIM}[INFO] $*${CLR_RESET}"
}

run_ox_mode_bin() {
    local target_dir="${CARGO_TARGET_DIR:-${ROOT_DIR}/target}"
    local bin_path="${target_dir}/debug/ox-mode"
    if [[ -L "${bin_path}" ]]; then
        log_fail "Refusing symlink ox-mode binary: ${bin_path}"
        return 1
    fi
    if [[ -f "${bin_path}" && -x "${bin_path}" ]]; then
        "${bin_path}" ${1+"$@"}
    else
        if ! command -v cargo >/dev/null 2>&1; then
            log_fail "cargo not found on PATH and ${bin_path} does not exist."
            return 1
        fi
        cargo run --quiet --bin ox-mode -- ${1+"$@"}
    fi
}

# ==============================================================================
# MODE 1: TESTING & QUALITY ASSURANCE
# ==============================================================================
mode_test() {
    local action="quick"
    if [[ $# -gt 0 && ! "$1" =~ ^- ]]; then
        action="$1"
        shift
    fi

    log_header "🧪 TEST & QUALITY ASSURANCE MODE (Action: ${action})"

    case "${action}" in
        quick)
            log_step "Running Quick Unit Tests (cargo test --workspace --lib)..."
            run_ox_mode_bin test quick ${1+"$@"}
            ;;
        lint)
            log_step "Running Lints & Code Formatting (cargo clippy & fmt)..."
            run_ox_mode_bin test lint ${1+"$@"}
            ;;
        flaky)
            if [[ $# -gt 0 && "$1" =~ ^[0-9]+$ ]]; then
                local iters="$1"
                case "${iters}" in
                    0*|*[!0-9]*)
                        echo -e "${CLR_RED}Error: Invalid flaky iterations '${iters}' (expected integer 1..1000).${CLR_RESET}" >&2
                        return 2
                        ;;
                esac
                if [[ ${#iters} -gt 4 || "${iters}" -lt 1 || "${iters}" -gt 1000 ]]; then
                    echo -e "${CLR_RED}Error: Invalid flaky iterations '${iters}' (expected integer 1..1000).${CLR_RESET}" >&2
                    return 2
                fi
                shift
                log_step "Running Flaky Test Detector (${iters} iterations)..."
                run_ox_mode_bin test flaky --iterations "${iters}" ${1+"$@"}
            else
                log_step "Running Flaky Test Detector..."
                run_ox_mode_bin test flaky ${1+"$@"}
            fi
            ;;
        full)
            log_step "Running Full Workspace Test Suite (unit + integration)..."
            run_ox_mode_bin test full ${1+"$@"}
            ;;
        *)
            echo -e "${CLR_YELLOW}Unknown test action '${action}'. Available: quick, lint, flaky, full.${CLR_RESET}" >&2
            return 1
            ;;
    esac
}

# ==============================================================================
# MODE 2: DEVELOPMENT & LOCAL CLUSTER
# ==============================================================================
mode_dev() {
    local action="fast"
    if [[ $# -gt 0 && ! "$1" =~ ^- ]]; then
        action="$1"
        shift
    fi

    log_header "⚡ DEVELOPMENT & LOCAL CLUSTER MODE (Action: ${action})"

    case "${action}" in
        fast)
            log_step "Running Fast Incremental Check (cargo check --workspace)..."
            run_ox_mode_bin dev fast ${1+"$@"}
            ;;
        watch|reload)
            log_step "Starting Live-Reload Watch Loop (auto re-check on file changes)..."
            run_ox_mode_bin dev watch ${1+"$@"}
            ;;
        cluster)
            log_step "Starting Local Dev Cluster (Master + 2 Workers)..."
            run_ox_mode_bin dev cluster ${1+"$@"}
            ;;
        status)
            log_step "Checking Cluster Health Status..."
            run_ox_mode_bin dev status ${1+"$@"}
            ;;
        stop)
            log_step "Stopping Local Dev Cluster..."
            run_ox_mode_bin dev stop ${1+"$@"}
            ;;
        *)
            echo -e "${CLR_YELLOW}Unknown dev action '${action}'. Available: fast, watch, cluster, status, stop.${CLR_RESET}" >&2
            return 1
            ;;
    esac
}

# ==============================================================================
# MODE 3: DOCUMENTATION & SPECIFICATION
# ==============================================================================
mode_doc() {
    local action="verify"
    if [[ $# -gt 0 && ! "$1" =~ ^- ]]; then
        action="$1"
        shift
    fi

    log_header "📚 DOCUMENTATION & ARCHITECTURE SPECIFICATION MODE (Action: ${action})"

    case "${action}" in
        verify)
            log_step "Verifying Markdown Documentation & Specification Integrity..."
            run_ox_mode_bin doc verify ${1+"$@"}
            ;;
        export|update)
            log_step "Exporting / Updating Unified Architecture & Protocol Specification..."
            run_ox_mode_bin doc export ${1+"$@"}
            ;;
        build)
            log_step "Building Source Documentation (cargo doc --workspace --no-deps)..."
            run_ox_mode_bin doc build ${1+"$@"}
            ;;
        *)
            echo -e "${CLR_YELLOW}Unknown doc action '${action}'. Available: verify, export, update, build.${CLR_RESET}" >&2
            return 1
            ;;
    esac
}

# ==============================================================================
# MODE 4: RESEARCH & PERFORMANCE BENCHMARKING
# ==============================================================================
mode_research() {
    local action="profile"
    if [[ $# -gt 0 && ! "$1" =~ ^- ]]; then
        action="$1"
        shift
    fi

    log_header "🔬 RESEARCH & PERFORMANCE BENCHMARKING MODE (Action: ${action})"

    case "${action}" in
        profile)
            log_step "Profiling Hardware Configuration & System Resources..."
            run_ox_mode_bin research profile ${1+"$@"}
            ;;
        bench)
            log_step "Running Micro-Benchmarks (Serde, Queue & Codec Throughput)..."
            run_ox_mode_bin research bench ${1+"$@"}
            ;;
        distributed)
            log_step "Running Distributed Scheduling Simulation Benchmark..."
            run_ox_mode_bin research distributed ${1+"$@"}
            ;;
        report)
            log_step "Generating Complete Research Report (target/research_report.json)..."
            run_ox_mode_bin research report ${1+"$@"}
            ;;
        *)
            echo -e "${CLR_YELLOW}Unknown research action '${action}'. Available: profile, bench, distributed, report.${CLR_RESET}" >&2
            return 1
            ;;
    esac
}

# ==============================================================================
# INTERACTIVE TERMINAL MENU
# ==============================================================================
interactive_menu() {
    run_ox_mode_bin -i
}

# ==============================================================================
# ENTRY POINT
# ==============================================================================
if [[ $# -eq 0 ]]; then
    interactive_menu
    exit 0
fi

MODE="$1"
shift || true

case "${MODE}" in
    test|tests|check-tests|verify|qa)
        mode_test ${1+"$@"}
        ;;
    dev|develop|development|cluster)
        mode_dev ${1+"$@"}
        ;;
    doc|docs|document|documentation|spec|specs)
        mode_doc ${1+"$@"}
        ;;
    research|bench|benchmark|benchmarks|profile|perf)
        mode_research ${1+"$@"}
        ;;
    -i|--interactive)
        interactive_menu
        ;;
    -h|--help|help)
        log_header "OxideSwarm Workflow Modes Helper (scripts/mode.sh)"
        echo -e "Usage:"
        echo -e "  ./scripts/mode.sh                     (Interactive TUI menu)"
        echo -e "  ./scripts/mode.sh test [quick|lint|flaky|full]"
        echo -e "  ./scripts/mode.sh dev [fast|cluster|status|stop]"
        echo -e "  ./scripts/mode.sh doc [verify|export|build]"
        echo -e "  ./scripts/mode.sh research [profile|bench|distributed|report]"
        echo -e ""
        echo -e "Or use the native Rust CLI binary:"
        echo -e "  ox-mode --help"
        echo -e "  rusty-grid mode --help"
        exit 0
        ;;
    *)
        echo -e "${CLR_RED}Error: Invalid workflow mode '${MODE}'.${CLR_RESET}" >&2
        echo -e "Supported modes: ${CLR_BOLD}test, dev, doc, research${CLR_RESET} (or run without arguments to open the interactive menu)." >&2
        exit 1
        ;;
esac
