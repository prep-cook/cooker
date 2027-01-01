#!/usr/bin/env python3
"""Run the live checker with Python's isolated mode."""

import sys
from pathlib import Path

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parent))

from live_check import main


if __name__ == "__main__":
    sys.exit(main())
