"""Regression cases for incomplete disclosure and calendar-year comparisons."""

import tempfile
import unittest
from calendar import monthrange
from datetime import date
from pathlib import Path

import fund_metrics
import multi_fund_metrics
import portfolio_exposure
from fund_metrics import Observation, analyze
from portfolio_exposure import analyze_portfolio


class FundAnalysisTests(unittest.TestCase):
    def test_output_hardlink_cannot_replace_input(self):
        for main, content, flags in (
            (portfolio_exposure.main, '{"funds":[{"name":"F","weight":1}]}', []),
            (fund_metrics.main, "date,fund\n2024-01-01,1\n2024-01-02,2\n", []),
            (multi_fund_metrics.main, "date,a,b\n2024-01-01,1,2\n2024-01-02,2,1\n", ["--fund-cols", "a", "b"]),
        ):
            with self.subTest(script=main.__module__), tempfile.TemporaryDirectory() as tmp:
                source, output = Path(tmp) / "input", Path(tmp) / "result.json"
                source.write_bytes(content.encode())
                output.hardlink_to(source)
                with self.assertRaisesRegex(ValueError, "output"):
                    main([str(source), *flags, "--output", str(output)])
                self.assertEqual(source.read_bytes(), content.encode())

    def test_large_internal_gap_omits_periodic_risk(self):
        observations = [Observation(date(2023, 12, 31), 100, 100)]
        observations.extend(Observation(date(2024, 12, d), 119 + d, 99 + d) for d in range(1, 32))
        analysis = analyze(observations, 0.02)
        self.assertTrue(any("336" in warning for warning in analysis["warnings"]))
        for period in analysis["periods"].values():
            self.assertIsNone(period["fund"]["annualized_volatility"])
            self.assertIsNone(period["fund"]["sharpe_ratio"])
            self.assertIsNone(period["benchmark"]["annualized_volatility"])
            self.assertIsNone(period["relative"]["tracking_error"])
            self.assertAlmostEqual(period["fund"]["cumulative_return"], 0.5)
        comparison = multi_fund_metrics.analyze_multi({"a": observations, "b": observations}, None)
        self.assertIsNone(comparison["pairwise_correlations"]["1y"][0]["correlation"])

    def test_disclosure_categories_have_exact_weights(self):
        for category, industry in (
            ("未披露/其他", {"Tech": 0.4}),
            ("未知", {"Tech": 0.2, "未知": 0.6}),
        ):
            for maximum in (0.5, 0.8):
                with self.subTest(category=category, maximum=maximum):
                    result = analyze_portfolio({
                        "funds": [{"name": "F", "weight": 1, "exposures": {"industry": industry}}],
                        "targets": {"industry": {category: {"max": maximum}}},
                        "limits": [{"dimension": "industry", "category": category, "max": maximum}],
                    })
                    self.assertEqual(result["uncertain_limits"], [])
                    if maximum == 0.5:
                        gap, = result["target_gaps"]
                        breach, = result["limit_breaches"]
                        self.assertAlmostEqual(gap["actual"], 0.6)
                        self.assertAlmostEqual(gap["adjustment_to_nearest_bound"], -0.1)
                        self.assertAlmostEqual(breach["actual"], 0.6)
                        self.assertAlmostEqual(breach["excess"], 0.1)
                    else:
                        self.assertEqual(result["target_gaps"], [])
                        self.assertEqual(result["limit_breaches"], [])

    def test_known_breach_with_undisclosed_exposure_is_a_range(self):
        result = analyze_portfolio({
            "funds": [{"name": "F", "weight": 1.0, "exposures": {"industry": {"Tech": 0.5}}}],
            "targets": {"industry": {"Tech": {"max": 0.3}}},
            "limits": [{"dimension": "industry", "category": "Tech", "max": 0.3}],
        })
        gap = result["target_gaps"][0]
        self.assertEqual(gap["status"], "above")
        self.assertIsNone(gap["actual"])
        self.assertIsNone(gap["adjustment_to_nearest_bound"])
        self.assertEqual(gap["known_weight"], 0.5)
        self.assertEqual(gap["upper_bound"], 1.0)
        self.assertAlmostEqual(gap["minimum_excess"], 0.2)
        self.assertAlmostEqual(gap["maximum_excess"], 0.7)
        self.assertEqual(result["limit_breaches"][0]["minimum_excess"], 0.2)

    def test_leap_year_includes_previous_december(self):
        observations = [Observation(date(2023, 12, 31), 100)]
        for month in range(1, 13):
            observations.append(Observation(date(2024, month, monthrange(2024, month)[1]), 110))
        year = analyze(observations, None)["periods"]["1y"]["fund"]
        self.assertEqual(year["start_date"], "2023-12-31")
        self.assertAlmostEqual(year["cumulative_return"], 0.1)
        self.assertEqual(year["return_observations"], 12)

    def test_sparse_series_does_not_turn_one_day_into_three_years(self):
        observations = [
            Observation(date(2021, 1, 1), 100),
            Observation(date(2024, 12, 30), 200),
            Observation(date(2024, 12, 31), 205),
        ]
        self.assertEqual(list(analyze(observations, None)["periods"]), ["all"])

    def test_code_and_label_match_one_position(self):
        result = analyze_portfolio({
            "funds": [{"name": "F", "code": "000001", "weight": 0.9}],
            "cash_weight": 0.1,
            "targets": {"fund": {"000001": {"min": 0.5}}},
            "limits": [
                {"dimension": "fund", "category": "000001", "max": 0.35},
                {"dimension": "fund", "category": "F [000001]", "max": 0.35},
                {"dimension": "fund", "max": 0.35},
            ],
        })
        self.assertEqual(result["target_gaps"], [])
        self.assertEqual([item["actual"] for item in result["limit_breaches"]], [0.9] * 3)

    def test_ambiguous_fund_code_is_rejected(self):
        with self.assertRaisesRegex(ValueError, "000001"):
            analyze_portfolio({
                "funds": [{"name": name, "code": "000001", "weight": 0.5} for name in ("A", "B")],
                "targets": {"fund": {"000001": {"min": 0.5}}},
            })

    def test_unknown_exposure_does_not_create_buy_signal(self):
        result = analyze_portfolio({
            "funds": [{"name": "F", "weight": 1.0}],
            "targets": {"industry": {"IT": {"min": 0.3}}},
            "limits": [{"dimension": "industry", "category": "IT", "max": 0.5}],
        })
        gap = result["target_gaps"][0]
        self.assertEqual(gap["status"], "insufficient_data")
        self.assertIsNone(gap["actual"])
        self.assertIsNone(gap["adjustment_to_nearest_bound"])
        self.assertEqual(result["limit_breaches"], [])
        self.assertEqual(result["uncertain_limits"][0]["category"], "IT")
