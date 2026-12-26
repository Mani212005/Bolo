#!/usr/bin/env python3
"""Builds assets/words/english.txt, the ordinary words that Bolo never takes for
a misheard vocabulary word.

    curl -LO https://downloads.sourceforge.net/wordlist/scowl-2020.12.07.zip
    unzip -d scowl scowl-2020.12.07.zip
    python3 scripts/words/build.py scowl

The words are sorted and run together. A capital letter begins each one and
says how many letters it shares with the word before: A none, B one, and so on.
"""
import os
import re
import sys
import unicodedata

KINDS = re.compile(r".+-(words|upper|contractions|proper-names)\.(\d+)")
# Everyday words that are newer than the list, first those that have a plural.
NEWER = [
    word + ending
    for word in """autosave backend backlink bugfix changelog chatbot codebase config
        crowdsource dashcam datasheet dropdown ebook filepath frontend geofence hackathon
        hardcode homescreen infographic keycap leaderboard lifecycle livestream lockscreen
        microservice namespace newsfeed permalink phablet photobomb repo repost roadmap
        rollout runbook screencast screenshare scrollbar signup stylesheet subfolder
        subreddit subtask teardown textbox timebox toolchain tooltip touchpoint unfollow
        unmute upsell userbase viewport vlog waitlist walkthrough webhook whitepaper
        wireframe workaround""".split()
    for ending in ("", "s")
] + """autocomplete autofill cybersecurity ecommerce esports fintech freemium middleware
    onboarding pushback telehealth uptime wellbeing""".split()
OUT = os.path.join(os.path.dirname(__file__), "../../assets/words/english.txt")


def main():
    final, words = os.path.join(sys.argv[1], "final"), set(NEWER)
    for name in os.listdir(final):
        kind = KINDS.fullmatch(name)
        if not kind or int(kind[2]) > 70:
            continue
        with open(os.path.join(final, name), encoding="latin1") as f:
            for word in f.read().lower().splitlines():
                word = unicodedata.normalize("NFKD", word).encode("ascii", "ignore").decode()
                word = word.removesuffix("'s")
                if re.fullmatch("[a-z]{3,}", word):
                    words.add(word)
    before, out = "", []
    for word in sorted(words):
        shared = len(os.path.commonprefix([word, before])[:25])
        out.append(chr(ord("A") + shared) + word[shared:])
        before = word
    with open(OUT, "w") as f:
        f.write("".join(out))
    print(f"{len(words)} words, {os.path.getsize(OUT)} bytes")


if __name__ == "__main__":
    main()
