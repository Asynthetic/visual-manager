#!/usr/bin/env python3
"""Decides whether GPUI on Linux can show a video as a new image for every frame.

present-check.py measure [--picture 1920x1080@60] [--seconds 60] [--objects N] APP
present-check.py recording [--picture 1920x1080] FILE

Build APP first:
    cargo +1.100.1 build --release --locked --features workloads

"measure" runs src/present.rs, samples the GPU memory of the app once a second with
nvidia-smi, and compares the result with the limits below. Every limit has a value up
to which it is a "go" and one above which it is a "no-go". Keep the window in front
and touch nothing. --objects puts a workspace behind the picture.

"recording" reads the pictures back from a recording of the window, which has to be
free of losses. Every picture has to be there once or more, in order, whole, in its
place and in its colors. The exit status is 1 if anything is wrong. Make it with:
    VISUAL_MANAGER_PRESENT=1920x1080@30 VISUAL_MANAGER_PHASES=Play APP
    ffmpeg -f x11grab -window_id ID -draw_mouse 0 -framerate 60 -i DISPLAY -t 10 \\
        -c:v libx264rgb -preset ultrafast -qp 0 FILE
The recording can miss a picture on its own when the computer is busy. The report of
the app says whether it showed all of them. --raw WIDTHxHEIGHT reads bare RGB instead
of a video, from standard input if FILE is "-".
"""

import argparse
import collections
import math
import os
import statistics
import subprocess
import sys
import threading
import time

# What draw() and paint() in src/present.rs do.
UNITS = 40
BACKGROUND = (255, 0, 255)
WHITE, BLACK = (255, 255, 255), (0, 0, 0)
RED, GREEN, BLUE, YELLOW = (255, 0, 0), (0, 255, 0), (0, 0, 255), (255, 255, 0)
shade = lambda counter: 40 + counter * 37 % 128

# Of 255. The gray of two pictures that follow each other differs by at least 37.
TOLERANCE, OTHER_PICTURE = 2, 18


def off(a, b):
    return max(abs(x - y) for x, y in zip(a, b))


class Screen:
    """One grabbed frame of the window."""

    def __init__(self, data, width, height):
        self.data, self.width, self.height = data, width, height

    def at(self, x, y):
        start = (int(y) * self.width + int(x)) * 3
        return tuple(self.data[start:start + 3])

    def find(self):
        """The edges of the picture: left, top, right and bottom."""
        def edge(pixels):
            return next((i for i, pixel in enumerate(pixels) if off(pixel, BACKGROUND) > TOLERANCE),
                        None)
        xs, ys = range(self.width), range(self.height)
        middle, center = self.height // 2, self.width // 2
        left = edge(self.at(x, middle) for x in xs)
        top = edge(self.at(center, y) for y in ys)
        if left is None or top is None:
            return None
        return (left, top, self.width - edge(self.at(x, middle) for x in reversed(xs)),
                self.height - edge(self.at(center, y) for y in reversed(ys)))


def read(screen, box, problems):
    """Checks one picture. Returns its counter and how far its circle is from where it
    should be, and adds what is wrong to the problems."""
    left, top, right, bottom = box
    unit, height = (right - left) / UNITS, bottom - top
    x, y = lambda units: left + units * unit, lambda units: top + units * unit
    tall = height / unit

    def expect(place, color, kind):
        if off(screen.at(*place), color) > TOLERANCE:
            problems.add(kind)

    counters = []
    for row in (1, tall - 1):
        counter = 0
        for bit in range(32):
            pixel = screen.at(x(4.5 + bit), y(row))
            is_set = pixel[1] > 127
            expect((x(4.5 + bit), y(row)), WHITE if is_set else BLACK, "color")
            counter = counter << 1 | is_set
        counters.append(counter)
    gray = (shade(counters[0]),) * 3
    if counters[0] != counters[1]:
        problems.add("mixed")
    for across in range(2, UNITS, 4):
        for step in range(9):
            down = 5 + (tall - 10) * step / 8
            if math.hypot(across - UNITS / 2, down - tall / 2) < tall / 4 + 1:
                continue
            error = off(screen.at(x(across), y(down)), gray)
            if error > TOLERANCE:
                problems.add("mixed" if error > OTHER_PICTURE else "color")

    for color, across, down in ((RED, 0, 0), (GREEN, 1, 0), (BLUE, 0, 1), (YELLOW, 1, 1)):
        # From that corner of the picture towards its middle.
        place = lambda dx, dy: (right - 1 - dx if across else left + dx,
                                bottom - 1 - dy if down else top + dy)
        side = 4 * unit
        for dx, dy, inside in ((side / 2, side / 2, True), (2, 2, True),
                               (side - 2, side * 0.75, True), (side + 1, side * 0.75, False),
                               (side / 2, side - 2, True), (side / 2, side + 1, False)):
            expect(place(dx, dy), color if inside else gray, "corner")

    center, middle, radius = (left + right) / 2, (top + bottom) / 2, height / 4
    distance = 0.0
    for dx, dy in ((1, 0), (-1, 0), (0, 1), (0, -1)):
        red = lambda step: screen.at(center + dx * step, middle + dy * step)[0]
        limit, step = (gray[0] + 255) / 2, 0
        while red(step) >= limit and step < 2 * radius:
            step += 1
        # Between the middles of the last pixel inside and the first one outside.
        inside = red(step - 1) if step else 255
        reach = step - 1 + (inside - limit) / max(inside - red(step), 1)
        # Middles of pixels lie half a pixel from where int() found them.
        start = (int(center) + 0.5 - center) * dx + (int(middle) + 0.5 - middle) * dy
        distance = max(distance, abs(reach + start - radius))
    if distance > 1:
        problems.add("circle")

    bar = screen.at(x(31), y(tall - 3.5))
    if not all(0.3 * gray[0] < channel < 0.7 * gray[0] for channel in bar):
        problems.add("overlay")
    text = (screen.at(column, y(tall - 3.5)) for column in range(int(x(8)), int(x(24))))
    if not any(min(pixel) > gray[0] for pixel in text):
        problems.add("overlay")
    return counters[0], distance


def grabbed(path, raw):
    """The frames of a recording, one after another."""
    if raw:
        width, height = map(int, raw.split("x"))
        source, process = sys.stdin.buffer if path == "-" else open(path, "rb"), None
    else:
        size = subprocess.run(["ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries",
                               "stream=width,height", "-of", "csv=p=0:s=x", path],
                              check=True, capture_output=True, text=True).stdout
        width, height = map(int, size.strip().split("x"))
        process = subprocess.Popen(["ffmpeg", "-v", "error", "-i", path, "-fps_mode", "passthrough",
                                    "-f", "rawvideo", "-pix_fmt", "rgb24", "-"],
                                   stdout=subprocess.PIPE)
        source = process.stdout
    while data := source.read(width * height * 3):
        if len(data) < width * height * 3:
            sys.exit("The recording ends within a frame.")
        yield Screen(data, width, height)
    if process and process.wait():
        sys.exit("ffmpeg could not read the recording.")


def recording(options):
    width, height = map(int, options.picture.split("@")[0].split("x"))
    wrong, first, box, farthest = collections.Counter(), {}, None, 0.0
    counters = []
    for number, screen in enumerate(grabbed(options.file, options.raw)):
        found, problems = screen.find(), set()
        if found is None:
            sys.exit(f"There is no picture in grab {number}.")
        if box is None:
            box = found
            across, down = box[2] - box[0], box[3] - box[1]
            if min(across, down) < 100 or abs(down - across * height / width) > 1:
                sys.exit(f"The picture is {across} x {down}, which is not {options.picture}.")
        if found != box:
            problems.add("moved")
        counter, distance = read(screen, box, problems)
        farthest = max(farthest, distance)
        # The number of a mixed picture means nothing.
        if "mixed" not in problems:
            if counters and counter < counters[-1]:
                problems.add("order")
            elif counters and counter > counters[-1] + 1:
                problems.add("skipped")
            counters.append(counter)
        for problem in problems:
            wrong[problem] += 1
            first.setdefault(problem, number)
    if not counters:
        sys.exit("The recording has no whole picture.")
    shown = collections.Counter(counters)
    held = collections.Counter(shown.values())
    print(f"grabs {sum(shown.values()) + wrong['mixed']}, pictures {len(shown)}, "
          f"from {counters[0]} to {counters[-1]}")
    print("pictures by the number of grabs that show them: "
          + ", ".join(f"{count} x {grabs}" for grabs, count in sorted(held.items())))
    print(f"circle at most {farthest:.2f} pixels from its place")
    for problem, count in sorted(wrong.items()):
        print(f"WRONG {problem}: {count} grabs, the first is {first[problem]}")
    if len(shown) < 2:
        sys.exit("WRONG the picture never changes")
    if wrong:
        sys.exit(1)
    print("Every picture is there, in order and whole.")


def sample_gpu(process, pid, samples):
    for line in process.stdout:
        cells = line.split()
        if len(cells) > 3 and cells[1] == str(pid) and cells[3].isdigit():
            samples.append((time.monotonic(), int(cells[3])))


def measure(options):
    environment = dict(os.environ, VISUAL_MANAGER_PRESENT=options.picture,
                       VISUAL_MANAGER_SECONDS=str(options.seconds),
                       VISUAL_MANAGER_OBJECTS=str(options.objects),
                       VISUAL_MANAGER_IMAGES="64" if options.objects else "0")
    environment.pop("VISUAL_MANAGER_PHASES", None)
    samples, rows, names, monitor = [], [], None, None
    app = subprocess.Popen([options.app], env=environment, stdout=subprocess.PIPE, text=True)
    try:
        try:
            monitor = subprocess.Popen(["nvidia-smi", "pmon", "-s", "m", "-d", "1"],
                                       stdout=subprocess.PIPE, text=True)
            threading.Thread(target=sample_gpu, args=(monitor, app.pid, samples),
                             daemon=True).start()
        except FileNotFoundError:
            print("nvidia-smi is missing, so the memory of the GPU is not measured.")
        for line in app.stdout:
            now, cells = time.monotonic(), line.strip().split(",")
            if names is None:
                names = cells
                print(line.strip() + ",gpu_mib", flush=True)
                continue
            row = dict(zip(names, cells))
            during = [mib for at, mib in list(samples) if now - float(row["seconds"]) <= at <= now]
            row["gpu_mib"] = str(statistics.median_high(during)) if during else ""
            rows.append(row)
            print(",".join(row.values()), flush=True)
        if app.wait():
            sys.exit(f"The app ended with {app.returncode}.")
    finally:
        for process in filter(None, (app, monitor)):
            process.terminate()
            process.wait()
    print()
    sys.exit(judge(rows, options.seconds))


def judge(rows, seconds):
    """Prints a verdict per limit. Returns why there is none, or nothing."""
    still = next((row for row in rows if row["mode"] == "Still"), None)
    play = [row for row in rows if row["mode"] == "Play"]
    if not still or len(play) < math.ceil(seconds / 60):
        return "The app did not finish, so there is no result."
    if any(row["active"] != "true" for row in rows):
        return "INVALID: another window was in front."
    if any(int(row["frames"]) < 2 for row in rows):
        return "INVALID: nothing was drawn."
    values = lambda name: [float(row[name]) for row in play if row[name]]
    share = lambda name: max(100 * float(row[name]) / (int(row["frames"]) - 1) for row in play)
    # The worst minute counts.
    above = lambda name: (max(values(name)) - float(still[name])
                          if values(name) and still[name] else None)
    verdicts = []

    def verdict(name, value, unit, go, stop, is_go=True):
        if value is None:
            word, value = "not measured", math.nan
        elif value > stop:
            word = "NO-GO"
        else:
            word = "go" if value <= go and is_go else "between"
        verdicts.append(word)
        limit = f"> {stop}" if stop < math.inf else "if it rises every minute"
        print(f"{word:12}  {name:28} {value:8.2f} {unit:4} go <= {go}, no-go {limit}")

    verdict("work, p50, above Still", above("work_p50"), "ms", 3, 6)
    verdict("draw, p99", max(values("draw_p99")), "ms", 6, 8)
    verdict("main thread", max(values("main_cpu"), default=None), "%", 25, 40)
    stuck = sum(int(row["stuck"]) for row in play)
    verdict(f"late frames ({stuck} stuck)", share("late"), "%", 0.5, 2, is_go=stuck == 0)
    verdict("GPU memory, above Still", above("gpu_mib"), "MiB", 150, 300)
    if len(play) > 1:
        for name, column in (("GPU memory", "gpu_mib"), ("own memory", "rss_mib")):
            level = values(column)
            growth = level[-1] - level[0] if len(level) == len(play) else None
            # Too much is a no-go only if it never stopped.
            rising = all(a < b for a, b in zip(level, level[1:]))
            verdict(f"{name}, growth", growth, "MiB", 16, 16 if rising else math.inf)
            print(f"{'':14}by minute: {' '.join(f'{mib:.0f}' for mib in level)}")
    # Waiting for the display hides work that ends before the wait does, so the first
    # limit alone could be too kind.
    for name in ("draw_p50", "submit_p50", "main_cpu"):
        level = " ".join(f"{value:.2f}" for value in values(name))
        print(f"{'':14}{name}: Still {still[name]}, Play {level}")
    starved = sum(int(row["starved"]) for row in play)
    if starved:
        print(f"{starved} pictures were not ready in time. That is no fault of GPUI, but it "
              "makes frames late.")
    # The worst of them is the result.
    print("Result:", next(word for word in ("NO-GO", "not measured", "between", "go")
                          if word in verdicts))
    return None


def main():
    options = argparse.ArgumentParser(description=__doc__,
                                      formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = options.add_subparsers(required=True)
    command = commands.add_parser("measure")
    command.add_argument("--picture", default="1920x1080@60")
    command.add_argument("--seconds", type=int, default=60)
    command.add_argument("--objects", type=int, default=0)
    command.add_argument("app")
    command.set_defaults(run=measure)
    command = commands.add_parser("recording")
    command.add_argument("--picture", default="1920x1080")
    command.add_argument("--raw")
    command.add_argument("file")
    command.set_defaults(run=recording)
    options = options.parse_args()
    options.run(options)


if __name__ == "__main__":
    main()
