"""Every case in tests/fixtures/day_verdicts.json and donation_prompt.json, through the generated Python bindings.

Run with the directory that holds ankiquest_rules.py and the native library:
    python test_day_verdicts.py <bindings dir> <day_verdicts.json>
"""

import json
import sys
import unittest
from pathlib import Path

BINDINGS, FIXTURE = sys.argv[1], sys.argv[2]
sys.path.insert(0, BINDINGS)

import ankiquest_rules as rules  # noqa: E402


def server(v):
    today = v["today"]
    return rules.ServerDay(
        streak=v["streak"],
        streak_state=rules.StreakState[v["streak_state"].upper()],
        day_ends_at=v["day_ends_at"],
        last_review_id=v["last_review_id"],
        today=rules.ServerToday(
            starts_at=today["starts_at"],
            reviews=today["reviews"],
            observed=today.get("observed", 0),
            time_ms=today["time_ms"],
            minutes=today["minutes"],
            streak_minutes=today["streak_minutes"],
        ),
    )


def shape(verdict):
    """The verdict in the fixture's own shape: None for a day that has ended."""
    if verdict.is_ended():
        return None
    v = verdict.verdict
    return {
        "met": v.met,
        "streak_state": v.streak_state.name.lower() if v.streak_state else None,
        "streak": v.streak,
        "reviews": v.reviews,
        "observed": v.observed,
        "time_ms": v.time_ms,
        "minutes": v.minutes,
        "streak_minutes": v.streak_minutes,
        "unsent": v.unsent,
        "label": v.label.name.lower(),
    }


class HistoryStreak(unittest.TestCase):
    def test_shared_history(self):
        with Path(FIXTURE).with_name("history_streak.json").open(encoding="utf-8") as f:
            fixture = json.load(f)
        self.assertTrue(fixture["days"] and fixture["quests"])
        for row in fixture["days"]:
            with self.subTest(row["name"]):
                day = dict(row["day"])
                day["phase"] = rules.HistoryPhase[day["phase"].upper()]
                result = rules.advance_history_day(rules.StreakBank(**row["bank"]), rules.ReplayDay(**day))
                self.assertEqual(
                    {"bank": {"streak": result.bank.streak, "freezes": result.bank.freezes},
                     "coverage": result.coverage.name.lower()},
                    row["expected"],
                )
        for row in fixture["quests"]:
            with self.subTest(row["name"]):
                day = dict(row["day"])
                day["phase"] = rules.HistoryPhase[day["phase"].upper()]
                award = rules.award_quest_freeze(row["freezes"], rules.QuestFreezeDay(**day))
                self.assertEqual({"freezes": award.freezes, "earned": award.earned}, row["expected"])


class ReviewXp(unittest.TestCase):
    def test_shared_xp(self):
        with Path(FIXTURE).with_name("review_xp.json").open(encoding="utf-8") as f:
            fixture = json.load(f)
        for group in ("reviews", "days", "levels"):
            self.assertTrue(fixture[group])
        for row in fixture["reviews"]:
            with self.subTest(row["name"]):
                weighting = rules.ReviewWeighting[row["weighting"].upper()]
                xp = rules.review_xp(row["kind"], row["last_ivl"], weighting, row["prior"], row["combo"])
                self.assertAlmostEqual(row["expected"], xp, delta=1e-9)
        for row in fixture["days"]:
            with self.subTest(day=row):
                self.assertEqual(row["expected"], rules.day_review_xp(row["review_xp"], row["streak"]))
        for row in fixture["levels"]:
            with self.subTest(xp=row["xp"]):
                result = rules.level_for(row["xp"])
                self.assertEqual(row["level"], result.level)
                self.assertEqual(row["xp_into_level"], result.xp_into_level)
                self.assertEqual(row["xp_for_next"], result.xp_for_next)


class DayVerdicts(unittest.TestCase):
    def test_every_case(self):
        with open(FIXTURE, encoding="utf-8") as f:
            cases = json.load(f)["cases"]
        self.assertTrue(cases)
        for case in cases:
            with self.subTest(case["name"]):
                pending = [rules.PendingReview(id=r["id"], time_ms=r.get("time_ms")) for r in case["pending"]]
                verdict = rules.today_verdict(server(case["server"]), pending, case["now_ms"])
                self.assertEqual(shape(verdict), case["expected"])


def prompt(v):
    if v["kind"] == "ask_later":
        return rules.DonationPrompt.ASK_LATER(until_ms=v["until_ms"])
    if v["kind"] == "never_ask":
        return rules.DonationPrompt.NEVER_ASK()
    if v["kind"] == "unasked":
        return rules.DonationPrompt.UNASKED()
    raise ValueError(v["kind"])


def choice(v):
    if v["kind"] == "enrolled":
        return rules.RecipientConsent.ENROLLED(disclosure=v["disclosure"])
    if v["kind"] == "opted_out":
        return rules.RecipientConsent.OPTED_OUT()
    if v["kind"] == "undecided":
        return rules.RecipientConsent.UNDECIDED()
    raise ValueError(v["kind"])


def consent(v):
    if v is None:
        return None
    return rules.DonationConsent(server=choice(v["server"]), campaign=choice(v["campaign"]))


def step(v):
    return rules.DonationStep(prompt=prompt(v["prompt"]), consent=consent(v["consent"]))


def inputs(v):
    return rules.DonationInputs(
        now_ms=v["now_ms"],
        export=rules.DonationExport[v["export"].upper()],
        disclosure=v["disclosure"],
        prompt=prompt(v["prompt"]),
        consent=consent(v["consent"]),
    )


def moment(v):
    """None for a withdrawal in the settings."""
    return None if v is None else rules.DonationMoment[v.upper()]


class CollectionConsent(unittest.TestCase):
    def test_collection_cases(self):
        with Path(FIXTURE).with_name("donation_prompt.json").open(encoding="utf-8") as f:
            fixture = json.load(f)
        for group in ("cases", "transitions", "uploads"):
            self.assertTrue(fixture[group])
            for case in fixture[group]:
                with self.subTest(group=group, name=case["name"]):
                    export = rules.DonationExport[case["export"].upper()]
                    disclosure = case["disclosure"]
                    expected = case["expected"]
                    if group == "uploads":
                        recipient = rules.DonationRecipient[case["recipient"].upper()]
                        actual = rules.donation_uploads(consent(case["consent"]), recipient, disclosure, export)
                        self.assertEqual(actual, expected)
                    elif group == "transitions":
                        event = rules.DonationEvent[case["event"].upper()]
                        actual = rules.donation_next(step(case), event, case["now_ms"], disclosure, export)
                        self.assertEqual(actual, step(expected))
                    else:
                        self.assertEqual(rules.donation_verdict(inputs(case)).name.lower(), expected)

    def test_moment_cases(self):
        with Path(FIXTURE).with_name("donation_prompt.json").open(encoding="utf-8") as f:
            fixture = json.load(f)
        for group in ("moment_cases", "moment_answers"):
            self.assertTrue(fixture[group])
        for case in fixture["moment_cases"]:
            with self.subTest(case["name"]):
                verdict = rules.donation_moment_verdict(inputs(case), moment(case["moment"]))
                self.assertEqual(verdict.name.lower(), case["expected"])
        for case in fixture["moment_answers"]:
            with self.subTest(case["name"]):
                actual = rules.donation_moment_answer(
                    prompt(case["prompt"]),
                    consent(case["consent"]),
                    moment(case["moment"]),
                    rules.DonationAnswer[case["answer"].upper()],
                    case["now_ms"],
                )
                self.assertEqual(actual, prompt(case["expected"]))


if __name__ == "__main__":
    unittest.main(argv=sys.argv[:1])
