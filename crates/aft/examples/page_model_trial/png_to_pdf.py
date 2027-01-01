"""Build an image-only PDF (one 200 dpi page per PNG, in argument order)."""

import argparse
from contextlib import ExitStack

from PIL import Image


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", help="output PDF")
    parser.add_argument("png", nargs="+", help="input pages in reading order")
    args = parser.parse_args()
    with ExitStack() as stack:
        pages = []
        for path in args.png:
            with Image.open(path) as source:
                if source.format != "PNG":
                    parser.error(f"not a PNG: {path}")
                with source.convert("RGBA") as image:
                    page = stack.enter_context(Image.new("RGB", image.size, "white"))
                    page.paste(image, mask=image.getchannel("A"))
                pages.append(page)
        pages[0].save(args.output, "PDF", save_all=True, append_images=pages[1:], resolution=200)


if __name__ == "__main__":
    main()
