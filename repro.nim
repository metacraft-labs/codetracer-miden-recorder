## Reprobuild dev env + build recipe for codetracer-miden-recorder.
##
## Mirrors the dev shell declared in ``flake.nix`` (Linux/macOS) and
## the Windows DIY env declared in ``env.ps1``. ``repro build`` /
## ``repro test`` reproduce the same artefacts and the same test set
## that ``just build`` / ``just test`` produce today.
##
## Per ``codetracer-specs/Repo-Requirements.md`` §2.8 the recipe
## expresses build and test execution NATIVELY through typed-tool
## edges (`cargo.build`, `cargo.test`). It does NOT delegate to
## `shell(command = "bash scripts/...")` wrappers for the Rust build /
## test — delegation defeats the engine's incremental-build,
## action-cache, per-test invalidation, and the CI sharding the engine
## grows into per ``reprobuild-specs/CI-Sharding.md``. The ONE
## ``sh.shell`` edge below wraps the repo's CLI-convention verification
## script, which is not a cargo target — it is a POSIX-shell assertion
## harness that ``just test`` runs after ``cargo test`` (see ``Justfile``
## ``test:``), so it is modelled as its own execute edge rather than
## dropped.
##
## On Windows the recipe drives real reprobuild tool provisioning via
## the tarball entries the ``uses:`` packages declare (cargo, rustc,
## nim, nimble, capnp). On Linux/macOS the Nix flake continues to
## supply the same toolchain. Either path produces byte-equivalent
## build outputs and the same test pass/fail set — CI cross-checks this
## through the side-by-side `ci.yml` (nix) + `ci-reprobuild.yml`
## (reprobuild) flow per Repo-Requirements §2.9.
##
## **This repo is a Rust CONSUMER of two sibling crates, but NOT a
## reprobuild ``uses: "<sibling>"`` consumer.** The recorder's
## ``Cargo.toml`` pulls in two crates from the sibling
## ``codetracer-trace-format`` repo via cargo ``path`` dependencies:
## ``codetracer_trace_types`` (``path =
## "../codetracer-trace-format/codetracer_trace_types"``) and
## ``codetracer_trace_writer_nim`` (``path =
## "../codetracer-trace-format/codetracer_trace_writer_nim"``). Both are
## resolved and compiled INSIDE cargo — out of reprobuild's reach — so
## they are NOT reprobuild library-threaded ``uses:`` consumptions
## (``codetracer-trace-format`` is a Rust workspace, not a Nim-library
## sibling in the AVAILABLE set). This matches how the sibling
## recorders (leo, circom, evm, cairo, …) model the identical
## dependency: the toolchain floor for the Nim FFI that
## ``codetracer_trace_writer_nim``'s ``build.rs`` compiles at cargo
## build time (``nim`` + ``nimble`` + ``capnp`` + ``zstd``) is declared
## in ``uses:``, and cargo does the cross-crate wiring itself. No
## sibling is therefore a build dependency; the only sibling ``deps``
## entries in the lock are the siblings CI clones, which ``pinned:``
## below declares so the clone actions can resolve them from the lock.
##
## **Per-test platform gating.** ``just test`` is ``cargo test
## --locked`` followed by the CLI-convention shell script and its
## target-directory regression test — no test
## FILE in this repo carries a per-host gate. The ``tests/*.rs`` suites
## record the pre-compiled ``.masm`` fixtures under
## ``test-programs/masm`` (and the mockchain / client-replay fixtures)
## and assert on the produced ``.ct`` container (piped through
## ``ct-print`` where content assertions are made) on every host cargo
## supports, so the single whole-workspace ``cargo.test`` execute edge
## below matches the repo's own ``just test`` one-for-one — there is no
## per-OS partition to model. The shell verify edges are
## POSIX-portable (``bash``) and are likewise unconditional.
##
## **Tool provisioning.** On Linux/macOS the default is ``path``: the
## nix dev shell puts ``cargo`` / ``rustc`` / ``nim`` / ``nimble`` /
## ``capnp`` / ``zstd`` / ``miden`` on ``PATH`` (and ``PKG_CONFIG_PATH``
## for libzstd + openssl), so the weak-local PATH resolver is the right
## default. On Windows the default is ``tarball``: activating the dev env
## realizes the tarball entries the ``uses:`` packages declare, so a
## runner or developer machine needs no preinstalled toolchain. Without
## a default ``repro build`` refuses to run with "typed tool
## provisioning is required for uses declarations".
##
## Miden: test corpus is pre-compiled MASM artefacts under
## ``test-programs/masm``; the recorder records them directly through
## the bundled Miden VM crate, no external Miden assembler is needed.

import repro_project_dsl
import repro_dsl_stdlib/foreign_env
import repro_dsl_stdlib/packages/sh
# A bare `uses: "chocolatey"` does not load the package's definition: it
# is not one of the stdlib's bundled selectors. Without this import Windows
# tarball provisioning finds no realization for it, and path mode looks for
# an executable named `chocolatey` rather than `choco`. Importing the module
# gives it its declared pinned tarball (choco 2.4.3).
import repro_dsl_stdlib/packages/chocolatey

package codetracer_miden_recorder:
  defaultToolProvisioning (when defined(windows): tarball else: path)

  # CI clones these siblings beside the checkout (.github/sibling-repos and
  # the `siblings:` lists in ci-windows-diy.yml and cross-repo-tests.yml),
  # and the clone actions resolve each one from the committed lock, so the
  # lock must pin them. No build edge declares them with `uses:`: they are
  # pinned, not used.
  pinned:
    "codetracer"
    "codetracer-trace-format"
    "codetracer-trace-format-nim"
    "codetracer-vscode-extension"
    "nix-blockchain-development"

  uses:
    # Rust toolchain — declared by version so the tarball-direct
    # provisioning entries in repro_dsl_stdlib/packages/cargo.nim /
    # rustc.nim resolve on Windows. On Linux/macOS the nix flake
    # supplies the same versions.
    "rustc >=1.85"
    "cargo >=1.85"
    # C compiler driver — rustc links through `cc`, and build scripts
    # (cc-rs, the Nim FFI) compile C. Declaring it puts its directory on
    # every cargo edge's PATH. Windows links with MSVC instead.
    when defined(linux):
      "gcc"
    elif defined(macosx):
      "clang"

    # Nim toolchain — the sibling ``codetracer_trace_writer_nim`` crate's
    # build.rs compiles a Nim FFI static library at cargo build time via
    # ``nim c``; ``nimble`` resolves that FFI's nimble requirements.
    "nim >=2.2 <3.0"
    "nimble"

    # Cap'n Proto schema compiler used by the trace-format crates'
    # build.rs (``capnpc`` over the trace schema).
    "capnp"

    # libzstd headers + library, needed when linking the Nim FFI
    # static library into the cargo build (the FFI's C output
    # ``#include``s ``zstd.h`` and the CBOR+Zstd writer links libzstd).
    "zstd"

    # pkg-config + OpenSSL — openssl-sys consults pkg-config to find
    # OpenSSL on Linux/macOS. The Windows build uses the rustls-tls
    # feature instead so neither is on the windows toolchain floor.
    when not defined(windows):
      "pkg-config"
      "openssl"

    # POSIX shell — drives the CLI-convention verification edges below,
    # the same ``bash tests/verify-cli-convention-no-silent-skip.sh`` and
    # ``bash tests/verify-cli-convention-honours-cargo-target-dir.sh``
    # steps ``just test`` runs after ``cargo test``.
    "sh"
    "bash"
    "dirname"
    "grep"
    # The target-dir regression test builds scratch stub checkouts, marks
    # a planted stale binary executable and finds the stub's build by
    # name.
    "mktemp"
    "mkdir"
    "cp"
    "chmod"
    "find"
    "rm"
    # ``nimble install --depsOnly`` in ``codetracer_trace_writer_nim``'s
    # build.rs fetches the FFI's requirements with git.
    "git"
    # just runs the Justfile recipes, which CI's cross-check steps call
    # through `dev-exec` (`repro exec`), so it must be declared here: the
    # activated environment's PATH is the runner's plus the declared tools,
    # and the Windows runner has no `just`.
    "just"
    # `choco pack` / `choco push` in .github/workflows/publish-chocolatey.yml.
    # Windows-guarded because Chocolatey is a Windows package manager with no
    # POSIX build, so an unguarded entry would fail to resolve on Linux/macOS.
    when defined(windows):
      "chocolatey"

  executable codetracerMidenRecorder:
    name: "codetracer-miden-recorder"

  devEnv:
    when not defined(windows):
      useFlakeDevShell()

    activity "default"

  build:
    # ---- Primary build edge (the `default` collection) ----------------
    #
    # Native cargo build for the recorder binary. Enrolled into the
    # conventional ``default`` collection per
    # reprobuild-specs/Build-Graph-Collections.md §"`default`"; this
    # makes ``repro build`` (no positional target) materialise this
    # edge's closure.
    #
    # ``locked = true`` because this repo DOES check in ``Cargo.lock``
    # (``git ls-files`` tracks it): the build must fail rather than
    # silently regenerate the lock if a member's ``Cargo.toml`` or a
    # sibling path-dep's resolution drifts from the pinned lock.
    #
    # The recorder has no ``build.rs`` of its own; the only inputs are
    # the manifest, the lock, and the ``src`` tree. The sibling
    # trace-format crates cargo pulls in via ``path`` deps are tracked
    # per-crate at action-end by cargo's own ``.d`` depfiles under
    # ``target/*/deps`` (the makeDepfile dependency policy the cargo
    # package declares).
    const binarySuffix = (when defined(windows): ".exe" else: "")
    const recorderBinary =
      "target/release/codetracer-miden-recorder" & binarySuffix

    let recorderBuild = cargo.build(
      locked = true,
      release = true,
      actionId = "codetracer-miden-recorder.cargo-build",
      extraInputs = @[
        "Cargo.toml", "Cargo.lock",
        "src"
      ],
      extraOutputs = @[recorderBinary])
    discard collect("default", @[recorderBuild])

    # ---- Test-binary build + run edges (the `test` collection) -------
    #
    # Two-stage shape per Repo-Requirements.md §2.8: `cargo.test(noRun =
    # true)` builds every cargo test binary into
    # `target/debug/deps/<crate>-<hash>` (the engine tracks the deps
    # directory as the build edge's effect set because the hashed
    # filename floats with input content); `cargo.test(noRun = false)`
    # then runs the binaries in one cargo invocation. The execute edge
    # depends on the build edge so the engine only re-runs tests when
    # an input changed since the last successful execution.
    #
    # ``test-programs`` is an input because the ``tests/*.rs`` suites
    # record the pre-compiled ``.masm`` fixtures (and the mockchain /
    # client-replay corpora) at test time — a fixture edit must
    # invalidate the test run.
    #
    # Per-test execute edges fall out automatically once the
    # ct-test-runner cargo adapter lands per
    # reprobuild-specs/Test-Edges-And-Parallel-Runner.milestones.org
    # §M4 — the whole-binary edge becomes a fan-out point without
    # changing this recipe.

    let testsBuild = cargo.test(
      locked = true,
      noRun = true,
      actionId = "codetracer-miden-recorder.cargo-test-build",
      extraInputs = @[
        "Cargo.toml", "Cargo.lock",
        "src", "tests", "test-programs"
      ],
      extraOutputs = @["target/debug/deps"])

    let testsRun = cargo.test(
      locked = true,
      actionId = "codetracer-miden-recorder.cargo-test-run",
      after = @[testsBuild.action],
      extraInputs = @[
        "Cargo.toml", "Cargo.lock",
        "src", "tests", "test-programs",
        "target/debug/deps"
      ])

    # ---- CLI-convention verification edge -----------------------------
    #
    # ``just test`` runs ``bash
    # tests/verify-cli-convention-no-silent-skip.sh`` after ``cargo
    # test``. The script asserts the recorder's ``--help`` / ``--version``
    # surface complies with ``Recorder-CLI-Conventions.md`` (no
    # ``--format`` leak, ``--out-dir`` / ``ct print`` present, the env-var
    # fallbacks referenced in source). It is not a cargo target, so it is
    # modelled as its own ``sh.shell`` execute edge rather than dropped —
    # reproducing the repo's full ``just test`` set. The script itself
    # does ``cargo build --locked --quiet`` (a no-op once the recorder is
    # built), then runs the recorder through ``cargo run --locked --quiet
    # --bin codetracer-miden-recorder``, so it finds it in whatever target
    # directory Cargo used; ``after`` the cargo test-build edge guarantees
    # that binary exists before the script runs. Non-cacheable: the script inspects a runtime binary via
    # automatic monitoring and asserts on ``--help`` text, so it is
    # re-run every ``repro test`` pass (matching ``just test``).
    let cliVerify = shell(
      command = "bash tests/verify-cli-convention-no-silent-skip.sh",
      actionId = "codetracer-miden-recorder.verify-cli-convention",
      after = @[testsBuild.action],
      extraInputs = @[
        "tests/verify-cli-convention-no-silent-skip.sh",
        "Cargo.toml", "Cargo.lock", "src"
      ],
      cacheable = false)

    # ---- CLI-verifier target-directory regression edge -----------------
    #
    # ``just test`` runs ``bash
    # tests/verify-cli-convention-honours-cargo-target-dir.sh`` right
    # after the CLI-convention script. It copies that script, unchanged,
    # into scratch checkouts of a stub crate (no ``target/`` by
    # construction) and requires it to follow ``CARGO_TARGET_DIR`` and
    # ``build.target-dir``, to ignore a stale ``target/debug`` binary,
    # and to fail when the crate does not build. It builds only the stub,
    # never the recorder, so it has no ``after``. Non-cacheable, like
    # the script it checks (matching ``just test``).
    let cliTargetDirVerify = shell(
      command = "bash tests/verify-cli-convention-honours-cargo-target-dir.sh",
      actionId = "codetracer-miden-recorder.verify-cli-convention-target-dir",
      extraInputs = @[
        "tests/verify-cli-convention-honours-cargo-target-dir.sh",
        "tests/verify-cli-convention-no-silent-skip.sh"
      ],
      cacheable = false)

    # ---- Tool identities each edge runs --------------------------------
    #
    # A ``uses:`` declaration alone does not reach an edge: under typed
    # provisioning an action's PATH (and pkg-config search path) is built
    # from the tool identities registered on it. Without these the cargo
    # edges ran with no ``nim`` / ``nimble`` on PATH, and
    # ``codetracer_trace_writer_nim``'s build.rs failed at ``nimble install
    # --depsOnly``; on macOS they also ran without the Nix clang wrapper, so
    # linking zstd-sys's build script failed on ``-liconv``. Every cargo edge
    # builds that crate, so each gets what its build scripts run: ``nimble``
    # (which fetches with ``git``) and ``nim`` for the Nim FFI, ``capnp`` for
    # ``codetracer_trace_format_capnp``, the C compiler for cc-rs builds
    # (zstd-sys, ring, ...) and rustc's link step, and ``pkg-config``, which
    # the ``pkg-config`` crate consults for system libraries.
    # Windows registers no C compiler: Cargo links with MSVC there and the
    # Nim FFI compiles with ``--cc:vcc``. The CLI check runs ``cargo build``
    # itself, so it takes the same set plus its script's own tools.
    for action in [recorderBuild, testsBuild.action, testsRun.action, cliVerify]:
      appendRegisteredActionToolIdentityRefs(action.id,
        ["cargo", "rustc", "nim", "nimble", "git", "capnp", "zstd"])
      when defined(linux):
        appendRegisteredActionToolIdentityRefs(action.id, ["gcc", "pkg-config"])
      elif defined(macosx):
        appendRegisteredActionToolIdentityRefs(action.id, ["clang", "pkg-config"])
    appendRegisteredActionToolIdentityRefs(cliVerify.id, ["sh", "bash", "dirname", "grep"])
    # The target-dir regression test builds only a dependency-free stub
    # crate: ``cargo`` and ``rustc``, the C compiler as rustc's linker,
    # and its script's own tools.
    appendRegisteredActionToolIdentityRefs(cliTargetDirVerify.id,
      ["cargo", "rustc", "sh", "bash", "dirname", "grep", "mktemp", "mkdir",
        "cp", "chmod", "find", "rm"])
    when defined(linux):
      appendRegisteredActionToolIdentityRefs(cliTargetDirVerify.id, ["gcc"])
    elif defined(macosx):
      appendRegisteredActionToolIdentityRefs(cliTargetDirVerify.id, ["clang"])

    discard collect("test", @[testsRun.action, cliVerify, cliTargetDirVerify])
