"""Check the node's dependency graph without unifying it with the DST runner."""

import subprocess


def check_node(*options):
    tree = subprocess.check_output(
        [
            "cargo", "tree", "--locked", "-p", "ckb", "--edges", "normal,build",
            "--prefix", "none", "--format", "{p}|{f}", *options,
        ],
        text=True,
    )
    for line in tree.splitlines():
        package, features = line.rsplit("|", 1)
        name = package.split()[0]
        enabled = set(features.removesuffix(" (*)").split(","))
        if name in {"ckb-dst", "turmoil"} or (
            name.startswith("ckb") and enabled & {"simulation", "turmoil-transport"}
        ):
            raise SystemExit(f"DST dependency in node build {options or 'default'}: {line}")


if __name__ == "__main__":
    check_node()
    check_node("--features", "with_sentry,with_dns_seeding")
