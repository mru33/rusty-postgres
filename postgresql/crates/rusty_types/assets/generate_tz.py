"""Generate compact TZif v2 byte arrays for the embedded test zones."""

import struct
from datetime import datetime, timezone
from pathlib import Path


def epoch(year, month, day, hour=0):
    return int(datetime(year, month, day, hour, tzinfo=timezone.utc).timestamp())


def build(transitions, types, footer):
    """Build a TZif v2 file.

    transitions: list of (epoch_seconds, type_index)
    types: list of (utoff_seconds, isdst, abbreviation)
    footer: POSIX TZ string
    """
    times = [item[0] for item in transitions]
    indexes = [item[1] for item in transitions]
    abbreviations = bytearray()
    abbreviation_indexes = []
    for _, _, abbreviation in types:
        abbreviation_indexes.append(len(abbreviations))
        abbreviations.extend(abbreviation.encode("ascii"))
        abbreviations.append(0)

    def block(time_format):
        output = bytearray()
        for value in times:
            output.extend(struct.pack(time_format, value))
        output.extend(indexes)
        for (offset, isdst, _), abbreviation_index in zip(types, abbreviation_indexes):
            output.extend(struct.pack(">i", offset))
            output.append(1 if isdst else 0)
            output.append(abbreviation_index)
        output.extend(abbreviations)
        return bytes(output)

    def header(version):
        return (
            b"TZif"
            + version
            + b"\x00" * 15
            + struct.pack(
                ">6I", 0, 0, 0, len(times), len(types), len(abbreviations)
            )
        )

    first = header(b"2") + block(">i")
    second = header(b"2") + block(">q")
    footer_bytes = b"\n" + footer.encode("ascii") + b"\n"
    return first + second + footer_bytes


def rust_bytes(name, data):
    lines = [f'    ("{name}", &[']
    for start in range(0, len(data), 16):
        chunk = data[start : start + 16]
        lines.append("        " + ", ".join(f"0x{byte:02x}" for byte in chunk) + ",")
    lines.append("    ]),")
    return "\n".join(lines)


zones = []

zones.append(
    (
        "UTC",
        build([], [(0, False, "UTC")], "UTC0"),
    )
)

zones.append(
    (
        "America/New_York",
        build(
            [
                (epoch(2021, 3, 14, 7), 1),
                (epoch(2021, 11, 7, 6), 0),
                (epoch(2022, 3, 13, 7), 1),
                (epoch(2022, 11, 6, 6), 0),
            ],
            [(-5 * 3600, False, "EST"), (-4 * 3600, True, "EDT")],
            "EST5EDT,M3.2.0,M11.1.0",
        ),
    )
)

zones.append(
    (
        "Europe/Berlin",
        build(
            [
                (epoch(2021, 3, 28, 1), 1),
                (epoch(2021, 10, 31, 1), 0),
                (epoch(2022, 3, 27, 1), 1),
                (epoch(2022, 10, 30, 1), 0),
            ],
            [(3600, False, "CET"), (7200, True, "CEST")],
            "CET-1CEST,M3.5.0,M10.5.0/3",
        ),
    )
)

zones.append(
    (
        "Asia/Kolkata",
        build([], [(5 * 3600 + 1800, False, "IST")], "IST-5:30"),
    )
)

zones.append(
    (
        "Australia/Lord_Howe",
        build(
            [
                (epoch(2021, 4, 4, 2), 1),
                (epoch(2021, 10, 3, 2), 0),
                (epoch(2022, 4, 3, 2), 1),
                (epoch(2022, 10, 2, 2), 0),
            ],
            [(11 * 3600, True, "+11"), (10 * 3600 + 1800, False, "+1030")],
            "<+1030>-10:30<+11>-11,M10.1.0,M4.1.0",
        ),
    )
)

output = [
    "//! TZif bytes for zones used by tests and offline resolution.",
    "//!",
    "//! The data is generated from the transition tables in",
    "//! `assets/generate_tz.py` and embedded at compile time.",
    "",
    "/// Embedded zone name and TZif version 2 payload pairs.",
    "pub static EMBEDDED_ZONES: &[(&str, &[u8])] = &[",
]
for name, data in zones:
    output.append(rust_bytes(name, data))
output.append("];")
output.append("")

Path("postgresql/crates/rusty_types/src/embedded_tz.rs").write_text(
    "\n".join(output), encoding="utf-8"
)
