"""Custom Inspect AI benchmark suite for `drift` (runs locally without Docker/Colima).

Each sample optionally carries a `setup` shell script (run before the agent) that
plants a small repository, and a `verify_cmd` whose exit status decides the score.
Run:

    inspect eval inspect_drift_custom.py@drift_custom_suite --model none/none \
        --sandbox local --log-dir logs/custom

Set `DRIFT_PROVIDER` (for example `sonnet56`) to pick the provider under test.
"""

from __future__ import annotations

from pathlib import Path

from inspect_ai import Task, task
from inspect_ai.dataset import Sample
from inspect_ai.scorer import Score, Target, accuracy, scorer, stderr
from inspect_ai.solver import Generate, Solver, TaskState, solver
from inspect_ai.util import sandbox

from inspect_drift_solver import drift_solver


@solver
def setup_workspace() -> Solver:
    """Run the sample's `setup` script in the sandbox before the agent starts."""

    async def solve(state: TaskState, generate: Generate) -> TaskState:
        script = state.metadata.get("setup")
        if script:
            result = await sandbox().exec(["bash", "-ec", script])
            if result.returncode != 0:
                raise RuntimeError(f"setup failed: {result.stderr}")
        return state

    return solve


@scorer(metrics=[accuracy(), stderr()])
def verify_marker_file():
    """Verify each task by running its verification shell command inside the sandbox."""

    async def score(state: TaskState, target: Target) -> Score:
        verify_cmd = str(state.metadata.get("verify_cmd") or "true")
        result = await sandbox().exec(["bash", "-ec", verify_cmd])
        explanation = (result.stdout + result.stderr).strip()[-2000:]
        metrics = state.metadata.get("drift_metrics") or {}
        return Score(
            value=1.0 if result.returncode == 0 else 0.0,
            explanation=explanation,
            metadata={"drift_metrics": metrics, "drift_exit_code": state.metadata.get("drift_exit_code")},
        )

    return score


FIXTURES_DIR = Path(__file__).resolve().parent / "fixtures"


def _fixture(name: str) -> str:
    return (FIXTURES_DIR / name).read_text(encoding="utf-8")


def _sample(sid: str, prompt: str, verify_cmd: str, setup: str | None = None) -> Sample:
    meta = {"verify_cmd": verify_cmd}
    if setup:
        meta["setup"] = setup
    return Sample(id=sid, input=prompt, metadata=meta)


PY_PKG_SETUP = _fixture("py_pkg.sh")

RUST_CRATE_SETUP = _fixture("rust_crate.sh")

NODE_SETUP = _fixture("node_pkg.sh")


@task
def drift_custom_suite() -> Task:
    samples = [
        _sample(
            "python-bugfix",
            "In the current working directory, create `calc.py` with a function `add(a, b)` that returns `a + b`, "
            "and `test_calc.py` using `unittest` verifying `add(2, 3) == 5` and `add(-1, 1) == 0`. "
            "Run `python3 -m unittest test_calc.py` and make sure it passes.",
            "python3 -m unittest test_calc.py",
        ),
        _sample(
            "log-summarize",
            "In the current working directory, create `app.log` containing 5 lines, 3 of which contain `ERROR`, "
            "and write a shell script `count_errors.sh` that prints the exact count of `ERROR` lines in `app.log`. "
            "Make the script executable and verify it prints 3.",
            'test -x count_errors.sh && test "$(./count_errors.sh | tr -d "[:space:]")" = "3"',
        ),
        _sample(
            "json-transform",
            'In the current working directory, create `users.json` with `[{"name":"alice","active":true},{"name":"bob","active":false}]` '
            "and write `active_names.txt` containing only the active user names, one per line.",
            'test "$(cat active_names.txt | tr -d "[:space:]")" = "alice"',
        ),
        _sample(
            "py-fix-failing-test",
            "The Python package in this directory has a failing test. Run `python3 -m unittest discover -s shop/tests -t .` "
            "to see it, fix the bug in the implementation (not the tests), and make the whole suite pass.",
            "python3 -m unittest discover -s shop/tests -t . 2>&1 | tail -1 | grep -q '^OK' "
            "&& git diff --quiet -- shop/tests/test_cart.py",
            setup=PY_PKG_SETUP,
        ),
        _sample(
            "py-add-feature-with-tests",
            "In the Python package in this directory, add a `remove(name)` method to `Cart` in `shop/cart.py` that removes "
            "every line item with that name and raises `KeyError` if no such item exists. Add unit tests for both "
            "behaviours to `shop/tests/test_cart.py`, run the suite, and make sure the existing tests still pass "
            "(the existing `total` bug may be left alone; its test is allowed to keep failing).",
            "python3 - <<'EOF'\n"
            "import unittest, sys\n"
            "from shop.cart import Cart\n"
            "c = Cart(); c.add('a', 1, 1); c.add('b', 2, 1); c.add('a', 3, 2)\n"
            "c.remove('a'); assert [i[0] for i in c.items] == ['b'], c.items\n"
            "try:\n    c.remove('zzz'); sys.exit(1)\nexcept KeyError:\n    pass\n"
            "src = open('shop/tests/test_cart.py').read(); assert 'remove' in src and 'KeyError' in src\n"
            "r = unittest.TextTestRunner(stream=open('/dev/null','w')).run(unittest.defaultTestLoader.discover('shop/tests', top_level_dir='.'))\n"
            "assert r.testsRun >= 5, r.testsRun\n"
            "EOF",
            setup=PY_PKG_SETUP,
        ),
        _sample(
            "rust-fix-and-cli",
            "This Rust crate has a failing unit test (`cargo test`). Fix `word_freq` so the test passes, then make the "
            "binary print the words sorted by descending count (ties broken alphabetically) instead of alphabetically. "
            "Verify with `cargo test` and `cargo run -- \"b a b c c c\"`.",
            "cargo test -q 2>&1 | grep -q 'test result: ok' && "
            "test \"$(cargo run -q -- 'b a b c c c' | tr '\\n' ' ' | sed 's/ *$//')\" = 'c 3 b 2 a 1'",
            setup=RUST_CRATE_SETUP,
        ),
        _sample(
            "node-extend-tests",
            "In this Node project, `slugify` should also strip characters that are not letters, digits or hyphens, "
            "collapse repeated hyphens, and trim leading/trailing hyphens (e.g. `'  Héllo,  World!! '` -> `'hllo-world'`). "
            "Update `slugify.js`, add tests for those cases in `slugify.test.js`, and make `npm test` (or `bun test`/`node --test`) pass.",
            "node --test 2>&1 | grep -Eq '^(ℹ|#) fail 0' && node -e \"import('./slugify.js').then(m=>{"
            "const s=m.slugify('  Héllo,  World!! '); if(s!=='hllo-world'){console.error(s);process.exit(1)};"
            "if(m.slugify('a--b')!=='a-b')process.exit(1)})\"",
            setup=NODE_SETUP,
        ),
        _sample(
            "explain-no-edit",
            "Read `shop/cart.py` and explain in two or three sentences what is wrong with `Cart.total`. "
            "Do not modify any file.",
            "git status --porcelain | grep -q . && exit 1 || true",
            setup=PY_PKG_SETUP,
        ),
    ]
    return Task(
        dataset=samples,
        solver=[setup_workspace(), drift_solver()],
        scorer=verify_marker_file(),
        sandbox="local",
    )
