import os
import time
import random
import subprocess
import shutil

BASE_DIR = "/mnt/struct_1/pics/"
INTERVAL_SECONDS = 60
VALID_EXTENSIONS = {".jpg", ".jpeg", ".png", ".gif"}
BINARY_PATH = shutil.which("timba") or "target/release/timba"


def get_all_images(base_dir):
    images = []

    for root, dirs_, files in os.walk(base_dir):
        for file in files:
            ext = os.path.splitext(file)[1].lower()

            if ext in VALID_EXTENSIONS:
                images.append(os.path.join(root, file))

    return images


def start(image_path):
    """Starts a Timba window that takes further paths on its stdin."""
    return subprocess.Popen([BINARY_PATH, "--stdin", image_path], stdin=subprocess.PIPE)


def send(proc, image_path):
    """Sends the new path to the running Timba window."""
    if proc.poll() is not None:
        return False

    try:
        proc.stdin.write(os.fsencode(image_path) + b"\n")
        proc.stdin.flush()
        return True
    except OSError:
        return False


def main():
    images = get_all_images(BASE_DIR)

    if not images:
        print("No images found. Exiting.")
        return

    random.shuffle(images)
    print(f"Found {len(images)} images. Starting the loop...")

    # Start the first instance
    current_image = images.pop()
    print(current_image)
    proc = start(current_image)

    while images:
        time.sleep(INTERVAL_SECONDS)
        image_path = images.pop()
        print(image_path)

        if not send(proc, image_path):
            print("Window was closed, opening a new one...")
            proc = start(image_path)

    print("No more images left.")


if __name__ == "__main__":
    main()
