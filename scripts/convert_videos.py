"""Transcode the game's Bink movies into the simple format the port can play.

Android has no Bink decoder, so each movie becomes NAME.mjv (JPEG frames) plus
NAME.wav. Usage: python convert_videos.py <Assets/Bink> <output dir>
"""
import pathlib
import struct
import subprocess
import sys


def frame_rate(path):
    out = subprocess.run(
        ["ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries",
         "stream=r_frame_rate,width,height", "-of", "csv=p=0", str(path)],
        check=True, capture_output=True, text=True).stdout.strip()
    width, height, rate = out.split(",")
    num, den = rate.split("/")
    return int(width), int(height), int(num), int(den)


def jpeg_frames(path):
    proc = subprocess.Popen(
        ["ffmpeg", "-v", "error", "-i", str(path), "-an", "-c:v", "mjpeg", "-q:v", "6",
         "-pix_fmt", "yuvj420p", "-f", "image2pipe", "-"],
        stdout=subprocess.PIPE)
    data = proc.stdout.read()
    if proc.wait():
        raise SystemExit(f"ffmpeg failed on {path}")
    start = 0
    while start < len(data):
        end = data.index(b"\xff\xd9", start) + 2
        yield data[start:end]
        start = end


def main(source, target):
    target = pathlib.Path(target)
    target.mkdir(parents=True, exist_ok=True)
    for path in sorted(pathlib.Path(source).glob("*.bik")):
        width, height, num, den = frame_rate(path)
        frames = list(jpeg_frames(path))
        with open(target / (path.stem + ".mjv"), "wb") as out:
            out.write(b"MJV1" + struct.pack("<5I", width, height, num, den, len(frames)))
            for frame in frames:
                out.write(struct.pack("<I", len(frame)) + frame)
        subprocess.run(
            ["ffmpeg", "-v", "error", "-y", "-i", str(path), "-vn", "-c:a", "pcm_s16le",
             "-ar", "22050", str(target / (path.stem + ".wav"))], check=True)
        print(f"{path.name}: {len(frames)} frames")


if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2])
