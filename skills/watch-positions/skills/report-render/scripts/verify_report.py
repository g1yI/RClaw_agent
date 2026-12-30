"""Run the package verifier as a manifest entrypoint."""
import argparse


def parse_args():
    ap = argparse.ArgumentParser(description="Verify the contents and layout of a financial report.")
    ap.add_argument("pdf", metavar="FILE", help="the built .pdf or .docx")
    ap.add_argument("--render", metavar="DIR", help="save each page as a new PNG, without overwriting")
    ap.add_argument("--no-cjk", action="store_true", help="the deliverable is not Chinese")
    ap.add_argument("--json", action="store_true", help="emit the full report as JSON")
    return ap.parse_args()


if __name__ == "__main__":
    args = parse_args()
    try:
        from fin_report.verify import main
    except ImportError as exc:
        raise SystemExit(f"Report verification dependency unavailable: {exc}") from exc
    raise SystemExit(main(args))
