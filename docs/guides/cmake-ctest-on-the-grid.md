# Build and shard C/C++ CMake and CTest suites on the grid

## Goal

Run incremental C/C++ CMake builds in a persistent worker workspace (`submit --workspace`), fan out CTest suites across multiple isolated workers (`oxideswarm shard --count N`) using 1-based `OX_SHARD_INDEX` and `OX_SHARD_TOTAL` with CTest stride sharding (`ctest -I`), merge per-shard JUnit XML reports (`--junit-out`), and stop sibling shards early on failure (`--fail-fast`).

## Prerequisites

- **Workers must already have a C/C++ compiler, `cmake`, and `ctest` installed.** OxideSwarm syncs your source files with `--workspace` / `--sync` or stages them into shard sandboxes with `--input`; it does not install toolchains or download compilers inside tasks.
- An OxideSwarm `0.4.7` or later master and one or more workers authenticated with `--secret-file` (see [two-machine-cluster.md](two-machine-cluster.md) and [reference.md](../reference.md#complete-flag-reference); never use `--insecure`).
- Workers participating in persistent incremental builds need `--workspaces` and a private `--workspace-root` (`chmod 700` on Unix; see [offload-cargo-test.md](offload-cargo-test.md)).
- Under `--isolation fs` ([design 0033](../design/0033-os-level-task-isolation.md)):
  - On macOS, Apple Command Line Tools (`/usr/bin/clang`, `/usr/bin/make`) and Homebrew (`/opt/homebrew/bin/cmake`, `/opt/homebrew/bin/ctest`) are readable inside the Seatbelt profile. If you install CMake or a toolchain under your home directory (for example `~/local/cmake`), pass `--isolation-read-dir` ([design 0074](../design/0074-external-runtime-allowlist-and-gpu-workloads.md)).
  - On Linux and Windows, toolchains installed under user-profile directories (such as `%LOCALAPPDATA%` or `~/.local`) require `--isolation-read-dir` on the worker; system installations under `/usr` or `C:\Program Files` are readable by default.
- You can practice on a single macOS or Linux host by setting `<MASTER_IP>` to `127.0.0.1`, running a master on a private port, and starting two workers with distinct `--name`, `--workspace-root`, `--sandbox-base-dir`, and `--no-portal`.

## Steps

### 1. Start two isolated workers tagged for CMake

Label each CMake-capable worker with `--tag cmake` so `submit` and `shard` place C/C++ work only on machines that have the toolchain. Pass `--workspaces` to keep persistent `build/` directories across incremental runs.

On the first macOS or Linux worker machine (`cmake-w1`, bash/zsh):

```bash
mkdir -p "$HOME/ox-ws-1" "$HOME/ox-sb-1"
chmod 700 "$HOME/ox-ws-1" "$HOME/ox-sb-1"

oxideswarm worker \
  --master <MASTER_IP>:8088 \
  --secret-file "$HOME/.oxideswarm/cluster.secret" \
  --name cmake-w1 \
  --tag cmake \
  --isolation fs \
  --workspaces \
  --workspace-root "$HOME/ox-ws-1" \
  --sandbox-base-dir "$HOME/ox-sb-1" \
  --max-concurrency 2
```

On the second worker machine (`cmake-w2`, bash/zsh; add `--no-portal` if both workers share one machine):

```bash
mkdir -p "$HOME/ox-ws-2" "$HOME/ox-sb-2"
chmod 700 "$HOME/ox-ws-2" "$HOME/ox-sb-2"

oxideswarm worker \
  --master <MASTER_IP>:8088 \
  --secret-file "$HOME/.oxideswarm/cluster.secret" \
  --name cmake-w2 \
  --tag cmake \
  --isolation fs \
  --workspaces \
  --workspace-root "$HOME/ox-ws-2" \
  --sandbox-base-dir "$HOME/ox-sb-2" \
  --max-concurrency 2
```

Confirm both workers advertise `iso:fs`, `feat:workspaces`, and `cmake`.

On the client machine (bash/zsh):

```bash
oxideswarm workers \
  --master <MASTER_IP>:8088 \
  --secret-file "$HOME/.oxideswarm/cluster.secret" \
  --json
```

### 2. Create a minimal C++17 CMake + CTest project

Create a small project with two translation units (`src/ops.cpp` and `src/stats.cpp`) and six registered CTest cases so you can observe both incremental object reuse and multi-worker stride sharding. Avoid C `assert()` in tests if you build with `-DCMAKE_BUILD_TYPE=Release`, because `Release` defines `-DNDEBUG` and strips `assert()`.

On the client machine (create the directory layout):

```bash
mkdir -p cpp-demo/src cpp-demo/tests
```

On the client machine (create `cpp-demo/CMakeLists.txt`):

```cmake
cmake_minimum_required(VERSION 3.16)
project(grid_math LANGUAGES CXX)
set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)

add_library(grid_math STATIC src/ops.cpp src/stats.cpp)
target_include_directories(grid_math PUBLIC src)

enable_testing()
add_executable(math_tests tests/math_tests.cpp)
target_link_libraries(math_tests PRIVATE grid_math)

foreach(case_name add sub mul div_exact pow_int mean_int)
    add_test(NAME "math_${case_name}" COMMAND math_tests "${case_name}")
endforeach()
```

On the client machine (create `cpp-demo/src/ops.hpp`):

```cpp
#pragma once
#include <cstdint>
#include <vector>

namespace grid_math {
int64_t add(int64_t a, int64_t b);
int64_t sub(int64_t a, int64_t b);
int64_t mul(int64_t a, int64_t b);
int64_t div_exact(int64_t a, int64_t b);
int64_t pow_int(int64_t base, int exp);
int64_t mean_int(const std::vector<int64_t>& xs);
}
```

On the client machine (create `cpp-demo/src/ops.cpp`):

```cpp
#include "ops.hpp"
#include <stdexcept>

namespace grid_math {
int64_t add(int64_t a, int64_t b) { return a + b; }
int64_t sub(int64_t a, int64_t b) { return a - b; }
int64_t mul(int64_t a, int64_t b) { return a * b; }
int64_t div_exact(int64_t a, int64_t b) {
    if (b == 0 || a % b != 0) throw std::invalid_argument("not divisible");
    return a / b;
}
int64_t pow_int(int64_t base, int exp) {
    int64_t r = 1;
    for (int i = 0; i < exp; ++i) r *= base;
    return r;
}
}
```

On the client machine (create `cpp-demo/src/stats.cpp`):

```cpp
#include "ops.hpp"
#include <numeric>
#include <stdexcept>

namespace grid_math {
int64_t mean_int(const std::vector<int64_t>& xs) {
    if (xs.empty()) throw std::invalid_argument("empty");
    int64_t sum = std::accumulate(xs.begin(), xs.end(), int64_t{0});
    return sum / static_cast<int64_t>(xs.size());
}
}
```

On the client machine (create `cpp-demo/tests/math_tests.cpp`):

```cpp
#include "ops.hpp"
#include <chrono>
#include <cstdlib>
#include <iostream>
#include <string>
#include <thread>
#include <vector>

static int check_eq(const char* name, int64_t got, int64_t want) {
    if (got != want) {
        std::cerr << "FAIL " << name << ": got " << got << ", want " << want << "\n";
        return 1;
    }
    std::cout << "PASS " << name << "\n";
    return 0;
}

int main(int argc, char** argv) {
    if (argc < 2) return 2;
    std::string c = argv[1];
    if (c == "add") return check_eq("add", grid_math::add(17, 25), 42);
    if (c == "sub") return check_eq("sub", grid_math::sub(50, 8), 42);
    if (c == "mul") return check_eq("mul", grid_math::mul(6, 7), 42);
    if (c == "div_exact") return check_eq("div_exact", grid_math::div_exact(84, 2), 42);
    if (c == "pow_int") return check_eq("pow_int", grid_math::pow_int(2, 10), 1024);
    if (c == "mean_int") {
        if (const char* d = std::getenv("SLOW_MEAN_MS")) {
            std::this_thread::sleep_for(std::chrono::milliseconds(std::stoi(d)));
        }
        return check_eq("mean_int", grid_math::mean_int({10, 20, 30, 40}), 25);
    }
    std::cerr << "unknown case: " << c << "\n";
    return 2;
}
```

### 3. Run a cold build and warm incremental rebuild in a persistent workspace

First configure, build, and run all six tests inside a named workspace (`cmake-demo`). The master schedules the task onto a workspace-capable worker and retains `build/` in that workspace.

On the client machine (bash/zsh):

```bash
oxideswarm submit \
  --master <MASTER_IP>:8088 \
  --secret-file "$HOME/.oxideswarm/cluster.secret" \
  --workspace cmake-demo \
  --sync ./cpp-demo \
  --require-isolation fs \
  --require-tag cmake \
  --wait \
  -- sh -c 'cmake -S . -B build -DCMAKE_BUILD_TYPE=Release && cmake --build build -j2 && ctest --test-dir build --output-on-failure'
```

Edit only `cpp-demo/src/ops.cpp` and rerun `cmake --build` without reconfiguring. OxideSwarm uploads only the changed file and tree manifest blobs, routes back to the same worker by workspace affinity, and recompiles only `ops.cpp.o`.

On the client machine (bash/zsh):

```bash
printf '\n// warm incremental edit\n' >> cpp-demo/src/ops.cpp

oxideswarm submit \
  --master <MASTER_IP>:8088 \
  --secret-file "$HOME/.oxideswarm/cluster.secret" \
  --workspace cmake-demo \
  --sync ./cpp-demo \
  --require-isolation fs \
  --require-tag cmake \
  --wait \
  -- sh -c 'cmake --build build -j2 && ctest --test-dir build --output-on-failure'
```

### 4. Fan out CTest across two workers and merge JUnit XML

`oxideswarm shard` (`crates/cli/src/shard.rs`, [design 0103](../design/0103-ax2-sharded-runs.md)) injects 1-based `OX_SHARD_INDEX` (`1..=N`) and `OX_SHARD_TOTAL` (`N`) into every shard. CTest's built-in stride flag `-I <Start>,,<Stride>` is also 1-based, so `-I "$OX_SHARD_INDEX,,$OX_SHARD_TOTAL"` partitions the test list evenly across workers without external scripts (shard 1 runs tests 1, 3, 5; shard 2 runs tests 2, 4, 6).

Passing `--output-junit junit-shard.xml` matches `oxideswarm shard`'s default `--junit-glob '**/junit*.xml'`, so `--junit-out ./out/merged-ctest.xml` downloads and merges every shard's XML into one combined file.

On the client machine (bash/zsh):

```bash
mkdir -p ./out

oxideswarm shard \
  --master <MASTER_IP>:8088 \
  --secret-file "$HOME/.oxideswarm/cluster.secret" \
  --count 2 \
  --input ./cpp-demo:. \
  --require-isolation fs \
  --require-tag cmake \
  --junit-out ./out/merged-ctest.xml \
  --output-dir ./out/shards \
  --fail-fast \
  --json \
  -- sh -c 'cmake -S . -B build -DCMAKE_BUILD_TYPE=Release >/dev/null && cmake --build build -j2 >/dev/null && ctest --test-dir build --output-on-failure --output-junit junit-shard.xml -I "$OX_SHARD_INDEX,,$OX_SHARD_TOTAL"'
```

### 5. Verify fail-fast cancellation on a broken test

Temporarily break `add()` in `cpp-demo/src/ops.cpp` (`return a + b + 1;`) and slow down shard 2 via `--env SLOW_MEAN_MS=8000` so shard 1 fails while shard 2 is still running. `--fail-fast` sends `CancelTask` for the in-flight sibling shard and returns CTest's non-zero exit code (`8`).

On the client machine (bash/zsh):

```bash
oxideswarm shard \
  --master <MASTER_IP>:8088 \
  --secret-file "$HOME/.oxideswarm/cluster.secret" \
  --count 2 \
  --input ./cpp-demo:. \
  --require-isolation fs \
  --require-tag cmake \
  --env SLOW_MEAN_MS=8000 \
  --fail-fast \
  --json \
  -- sh -c 'cmake -S . -B build -DCMAKE_BUILD_TYPE=Release >/dev/null && cmake --build build -j2 >/dev/null && ctest --test-dir build --output-on-failure -I "$OX_SHARD_INDEX,,$OX_SHARD_TOTAL"'
```

Restore `cpp-demo/src/ops.cpp` (`return a + b;`) after checking the failure path.

## Verify

Inspect the merged JUnit report produced by Step 4 to confirm all six test cases ran across the two shards with zero failures.

On the client machine (bash/zsh):

```bash
grep -c '<testcase ' ./out/merged-ctest.xml
grep -E '<testsuite |<testcase ' ./out/merged-ctest.xml
```

Expected output:

```text
6
  <testsuite name="(empty)" tests="3" failures="0" disabled="0" skipped="0" ...>
    <testcase name="math_add" classname="math_add" ... status="run">
    <testcase name="math_mul" classname="math_mul" ... status="run">
    <testcase name="math_pow_int" classname="math_pow_int" ... status="run">
  <testsuite name="(empty)" tests="3" failures="0" disabled="0" skipped="0" ...>
    <testcase name="math_sub" classname="math_sub" ... status="run">
    <testcase name="math_div_exact" classname="math_div_exact" ... status="run">
    <testcase name="math_mean_int" classname="math_mean_int" ... status="run">
```

## Recorded run

Executed on `2026-12-04` on macOS Darwin `aarch64` (Apple Silicon, 10 cores, 32768 MB RAM), `oxideswarm` built from `master` commit `688ecfeb` (`rusty-grid 0.4.7`), Apple `clang 21.0.0`, `cmake 4.3.3` (`/opt/homebrew/bin/cmake`), GNU Make `3.81`, loopback master (`127.0.0.1:18390`) with two `--isolation fs --workspaces --tag cmake` workers (`cmake-w1`, `cmake-w2`) and private `HOME`/`OXIDESWARM_HOME` (`0700`):

| Check | Exit code | Wall time | Key observed output |
|---|---|---|---|
| Cold `--workspace cmake-demo --sync` build + 6 CTests | `0` | `1262 ms` (`exec 1213 ms`) | `cmake-w1`; uploaded `6/6` blobs (`3,143 B`); compiled `ops.cpp.o`, `stats.cpp.o`, `math_tests.cpp.o`; `6/6` tests passed. |
| Warm `--workspace cmake-demo --sync` after editing `src/ops.cpp` | `0` | `506 ms` (`exec 471 ms`) | Reused `cmake-w1`; uploaded `2/6` blobs (`835 B`, 4 already on master); recompiled only `ops.cpp.o` (`stats.cpp.o` cached); `6/6` tests passed. |
| `oxideswarm shard --count 2 --junit-out merged-ctest.xml --fail-fast` | `0` | `1409 ms` (`machines=2`) | `shard-01` (`cmake-w1`, `1355 ms`: `math_add`, `math_mul`, `math_pow_int`), `shard-02` (`cmake-w2`, `1335 ms`: `math_sub`, `math_div_exact`, `math_mean_int`); `merged-ctest.xml` written (`1,444 B`, `6` `<testcase>` entries). |
| Broken `add()` + `--env SLOW_MEAN_MS=8000 --fail-fast` | `8` | `1602 ms` (`failed=1, cancelled=1`) | `shard-01` failed (`FAIL add: got 43, want 42`, exit `8`, `1557 ms`); `--fail-fast` cancelled `shard-02` before its `8000 ms` sleep finished. |
| macOS `--isolation fs` without `--isolation-read-dir /opt/homebrew` | `0` | `16 ms` | `/opt/homebrew/bin/cmake --version` printed `cmake version 4.3.3` under Seatbelt without extra read-dir allowlisting. |

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `sh: cmake: command not found` inside a task | `cmake` is not installed on that worker or is outside the default `PATH` (for example `/opt/homebrew/bin` on non-interactive shells) | Install CMake on the worker, tag only prepared workers with `--tag cmake`, and pass `/opt/homebrew/bin` via `PATH` or start the worker with `PATH` containing the CMake bin directory. |
| `Operation not permitted` or `Access is denied` reading `cmake` or compiler under `--isolation fs` | Toolchain is installed under the worker's home directory or `%LOCALAPPDATA%` | Restart the worker with `--isolation-read-dir <TOOLCHAIN_DIR>` ([design 0074](../design/0074-external-runtime-allowlist-and-gpu-workloads.md)). |
| Worker refuses to start with `BaseDirUnsafe` | `--workspace-root` or `--sandbox-base-dir` has mode wider than `0700` on Unix or passes through a symlink | Create private directories under a canonical path and run `chmod 700` on each directory ([design 0021](../design/0021-private-default-sandbox-base.md)). |
| `assert()` test still passes after injecting a bug | `-DCMAKE_BUILD_TYPE=Release` defines `-DNDEBUG`, removing C `assert()` checks | Use explicit `if (...) return 1;` checks (or a test framework such as Catch2 / GoogleTest) instead of `assert()`, or build with `RelWithDebInfo` / `Debug`. |
| `--junit-out` is missing a shard's tests | CTest wrote an XML filename that did not match `--junit-glob` (default `**/junit*.xml`) | Name the output `junit-shard.xml` (`--output-junit junit-shard.xml`) or pass `--junit-glob` matching your filename. |
| `--workspace` and `--count 2` rejected together | Persistent workspaces are single-worker by design ([design 0039](../design/0039-agent-workspaces.md)) | Use `--workspace` with `oxideswarm submit` for single-worker incremental builds, and `--input <DIR>:.` with `oxideswarm shard --count N` for multi-worker test fan-out. |
