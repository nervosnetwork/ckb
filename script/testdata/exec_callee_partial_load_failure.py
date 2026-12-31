import struct
import sys


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: exec_callee_partial_load_failure.py OUTPUT")

    elf = bytearray(0x220)
    elf[:16] = b"\x7fELF\x02\x01\x01" + bytes(9)
    struct.pack_into(
        "<HHIQQQIHHHHHH",
        elf,
        16,
        2,
        243,
        1,
        0x100c4,
        64,
        0,
        0,
        64,
        56,
        2,
        64,
        0,
        0,
    )
    struct.pack_into(
        "<IIQQQQQQ",
        elf,
        64,
        1,
        5,
        0x100,
        0x100c4,
        0x100c4,
        12,
        12,
        4096,
    )
    struct.pack_into(
        "<IIQQQQQQ",
        elf,
        120,
        1,
        4,
        0x200,
        0x10000000,
        0x10000000,
        0,
        4096,
        4096,
    )

    elf[0x100:0x104] = bytes.fromhex("13050000")
    elf[0x104:0x108] = bytes.fromhex("9308d005")
    elf[0x108:0x10C] = bytes.fromhex("73000000")

    with open(sys.argv[1], "wb") as output:
        output.write(elf)


if __name__ == "__main__":
    main()
