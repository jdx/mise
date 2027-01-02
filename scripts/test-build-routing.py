"""Evaluate the job conditions of build-ubuntu.yml for each routing outcome."""

import re
import unittest
from pathlib import Path

WORKFLOW = Path(__file__).parents[1] / ".github/workflows/build-ubuntu.yml"
TOKEN = re.compile(r"'[^']*'|&&|\|\||!=|==|!|[(),]|[\w.-]+|\s+")
OPERATORS = {"&&": " and ", "||": " or ", "!": " not "}


def parse(text):
    """Read each job's needs and condition. CI has no YAML parser installed."""
    parts = re.split(r"^  ([\w-]+):\n", text.split("\njobs:\n")[1], flags=re.M)
    jobs = {}
    for name, body in zip(parts[1::2], parts[2::2]):
        needs = re.search(r"^    needs: (.+)$", body, flags=re.M)
        condition = re.search(
            r"^    if: (?:>-\n((?: {6}.*\n)+)|(.+)\n)", body, flags=re.M
        )
        text = condition[1] or condition[2]
        jobs[name] = (
            re.findall(r"[\w-]+", needs[1]) if needs else [],
            re.sub(r"^\$\{\{|\}\}$", "", text.strip()).strip(),
        )
    return jobs


def evaluate(expression, context, functions):
    source = ""
    position = 0
    while position < len(expression):
        token = TOKEN.match(expression, position)
        if not token:
            raise ValueError(f"cannot parse {expression[position:]!r}")
        position = token.end()
        word = token[0]
        if word in OPERATORS:
            source += OPERATORS[word]
        elif re.match(r"[A-Za-z_]", word) and word not in functions:
            source += f"get({word!r})"
        else:
            source += word
    # The checked-in workflow is the only input.
    return eval(
        " ".join(source.split()),
        {"__builtins__": {}},
        dict(functions, get=lambda key: context.get(key, "")),
    )


def run(outcomes, cancelled=False, **settings):
    """Return the result of every job, given how each one ends if it runs."""
    context = {
        "inputs.runner-policy": "maintainer",
        "inputs.bamboo": True,
        "inputs.elm": False,
        "inputs.boat": True,
        "vars.BAMBOO_BUILDS": "true",
        "vars.ELM_BUILDS": "true",
        "vars.BOAT_ENABLED": "true",
        "github.event_name": "pull_request",
        "github.head_ref": "feature",
        "github.run_attempt": 1,
    }
    context.update(settings)
    results = {}
    ancestors = {}
    for name, (needs, expression) in parse(WORKFLOW.read_text()).items():
        ancestors[name] = set(needs).union(*(ancestors[need] for need in needs))
        functions = {
            "cancelled": lambda: cancelled,
            "startsWith": lambda value, prefix: value.startswith(prefix),
        }
        chosen = evaluate(expression, context, functions)
        # GitHub adds success() to a condition without a status function. It
        # also fails when an indirect dependency was skipped.
        if "cancelled()" not in expression:
            chosen = chosen and all(
                results[job] == "success" for job in ancestors[name]
            )
        result, outputs = outcomes.get(name, ("success", {}))
        if not chosen:
            result, outputs = "skipped", {}
        results[name] = result
        context[f"needs.{name}.result"] = result
        for key, value in outputs.items():
            context[f"needs.{name}.outputs.{key}"] = value
    return results


REFUSED = ("success", {"admitted": ""})
ADMITTED = ("success", {"admitted": "true"})
AFFORDABLE = ("success", {"allowed": "true"})
BUILT = ("success", {"started": "1", "uploaded": "success"})


class BuildRouting(unittest.TestCase):
    def expect(self, ran, outcomes, **settings):
        results = run(outcomes, **settings)
        self.assertEqual(
            [job for job, result in results.items() if result != "skipped"], ran
        )

    def test_bamboo_refuses(self):
        self.expect(
            ["local-build", "boat-budget", "boat"],
            {"local-build": REFUSED, "boat-budget": AFFORDABLE, "boat": BUILT},
        )

    def test_bamboo_not_chosen(self):
        self.expect(
            ["boat-budget", "boat"],
            {"boat-budget": AFFORDABLE, "boat": BUILT},
            **{"inputs.bamboo": False},
        )

    def test_bamboo_builds(self):
        self.expect(["local-build"], {"local-build": ADMITTED})

    def test_bamboo_fails(self):
        # A real build failure must not get a second try elsewhere.
        for outputs in ({"admitted": "true"}, {}):
            self.expect(["local-build"], {"local-build": ("failure", outputs)})

    def test_elm_builds(self):
        elm = {"inputs.elm": True}
        self.expect(
            ["local-build", "elm-build"],
            {"local-build": REFUSED, "elm-build": ADMITTED},
            **elm,
        )
        self.expect(
            ["elm-build"],
            {"elm-build": ADMITTED},
            **{"inputs.elm": True, "inputs.bamboo": False},
        )
        # Bamboo took it, so elm stays free.
        self.expect(["local-build"], {"local-build": ADMITTED}, **elm)

    def test_elm_refuses(self):
        outcomes = {
            "local-build": REFUSED,
            "elm-build": REFUSED,
            "boat-budget": AFFORDABLE,
            "boat": BUILT,
        }
        ran = ["local-build", "elm-build", "boat-budget", "boat"]
        self.expect(ran, outcomes, **{"inputs.elm": True})
        self.expect(
            ["local-build", "elm-build", "hosted"],
            outcomes,
            **{"inputs.elm": True, "inputs.boat": False},
        )

    def test_elm_fails(self):
        for outputs in ({"admitted": "true"}, {}):
            self.expect(
                ["local-build", "elm-build"],
                {"local-build": REFUSED, "elm-build": ("failure", outputs)},
                **{"inputs.elm": True},
            )

    def test_elm_drained(self):
        self.expect(
            ["local-build", "hosted"],
            {"local-build": REFUSED},
            **{"inputs.elm": True, "vars.ELM_BUILDS": "", "inputs.boat": False},
        )

    def test_no_boat_budget(self):
        self.expect(
            ["local-build", "boat-budget", "hosted"], {"local-build": REFUSED}
        )

    def test_boat_refuses(self):
        self.expect(
            ["local-build", "boat-budget", "boat", "hosted"],
            {
                "local-build": REFUSED,
                "boat-budget": AFFORDABLE,
                "boat": ("failure", {}),
            },
        )

    def test_boat_not_eligible(self):
        for setting in (
            {"inputs.boat": False},
            {"vars.BOAT_ENABLED": ""},
            {"github.run_attempt": 2},
            {"github.head_ref": "release/1"},
        ):
            with self.subTest(setting):
                self.expect(
                    ["local-build", "hosted"], {"local-build": REFUSED}, **setting
                )

    def test_hosted_or_push(self):
        for setting in (
            {"inputs.runner-policy": "hosted"},
            {"github.event_name": "push"},
        ):
            with self.subTest(setting):
                self.expect(["hosted"], {}, **setting)

    def test_cancelled(self):
        self.expect(["local-build"], {"local-build": REFUSED}, cancelled=True)


if __name__ == "__main__":
    unittest.main()
