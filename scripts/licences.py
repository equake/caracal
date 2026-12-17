#!/usr/bin/env python3
"""Writes the licences of everything in a binary: licences.py <package> <target> <out>

Most of them ask for their text to go along with the program."""
import json
import os
import subprocess
import sys

MIT = """Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE."""
NAMES = ("LICENSE", "LICENCE", "COPYING", "NOTICE", "COPYRIGHT", "UNLICENSE")
ROOT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..")


def cargo(*args):
    run = subprocess.run(["cargo", *args], cwd=ROOT, stdout=subprocess.PIPE, check=True)
    return run.stdout.decode("utf-8")


def read(path):
    with open(path, encoding="utf-8", errors="replace") as file:
        return file.read().replace("\r\n", "\n").strip()


def texts(package):
    folder = os.path.dirname(package["manifest_path"])
    files = [os.path.join(folder, f) for f in sorted(os.listdir(folder))]
    found = [read(f) for f in files
             if os.path.isfile(f) and os.path.basename(f).upper().startswith(NAMES)]
    if found:
        return found
    licence = package["license"] or ""
    note = "The package has no licence file. It declares: " + licence
    if package["authors"]:
        note += "\nAuthors: " + ", ".join(package["authors"])
    return [note + ("\n\n" + MIT if "MIT" in licence else "")]


def main():
    package, target, out = sys.argv[1:]
    tree = cargo("tree", "--locked", "-p", package, "--target", target, "-e", "normal",
                 "--prefix", "none", "-f", "{p}")
    # "name v1.2.3 (notes)"
    used = {tuple(line.split()[:2]) for line in tree.splitlines() if line.strip()}
    metadata = json.loads(cargo("metadata", "--format-version", "1", "--locked"))
    by_text = {}
    for p in metadata["packages"]:
        if p["source"] and (p["name"], "v" + p["version"]) in used:
            for text in texts(p):
                by_text.setdefault(text, []).append(
                    "{name} {version} ({license})".format(**p))
    assert len(by_text) > 20, "too few licences"
    script = read(os.path.join(ROOT, "scripts", "build-ffmpeg.sh"))
    version = next(line[8:] for line in script.splitlines() if line.startswith("VERSION="))
    by_text[read(os.path.join(ROOT, "LICENSES", "LGPL-2.1.txt"))] = [
        "FFmpeg " + version + " (LGPL 2.1 or later), https://ffmpeg.org, unmodified; "
        "scripts/build-ffmpeg.sh in the source of Caracal builds it"]
    with open(out, "w", encoding="utf-8", newline="\n") as file:
        file.write("Caracal is under the MIT licence:\n\n" + read(os.path.join(ROOT, "LICENSE")))
        file.write("\n\nIt includes the following software. Slint is used under its "
                   "royalty-free licence.\nThis software is based in part on the work of the "
                   "Independent JPEG Group.\n")
        for text, packages in sorted(by_text.items(), key=lambda i: i[1][0].lower()):
            file.write("\n" + "=" * 80 + "\n" + "\n".join(packages) + "\n\n" + text + "\n")


main()
