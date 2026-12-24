"""Makes wire.bin and expected.json. metadata.txt has the form a PPK2 sends, with rounded constants. The first 2000 samples
of wire.bin were read from a real PPK2 (output off); the other samples are made to reach every range, all digital inputs and lost samples.

    python make.py [recording.bin]      without a recording, the samples already in wire.bin are used"""
import json, pathlib, random, re, struct, sys

here = pathlib.Path(__file__).parent
text = (here / "metadata.txt").read_text()
C = {k: [float(re.search(rf"^{k}{r}: (\S+)", text, re.M)[1]) for r in range(5)] for k in ("R", "GS", "GI", "O", "S", "I", "UG")}
real = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else here / "wire.bin").read_bytes()[:8000]
words = list(struct.unpack("<2000I", real))
rnd, counter = random.Random(1), (words[-1] >> 18) & 63
for n in range(1000):
    counter = (counter + (1 if n % 97 else rnd.randint(2, 63))) & 63
    words.append(rnd.randrange(1 << 14) | (n % 5) << 14 | counter << 18 | rnd.randrange(256) << 24)


def amps(word, volts):
    r = (word >> 14) & 7
    x = ((word & 0x3FFF) * 4 - C["O"][r]) * (1.8 / 163840 / C["R"][r])
    return C["UG"][r] * (x * (C["GS"][r] * x + C["GI"][r]) + C["S"][r] * volts + C["I"][r])


out = []
for mv in (800, 5000):
    last, rows = None, []
    for w in words:
        c = (w >> 18) & 63
        rows.append([amps(w, mv / 1000), w >> 24, 0 if last is None else (c - last - 1) & 63])
        last = c
    out.append({"voltage_mv": mv, "samples": rows})
(here / "wire.bin").write_bytes(struct.pack(f"<{len(words)}I", *words))
(here / "expected.json").write_text(json.dumps(out))
