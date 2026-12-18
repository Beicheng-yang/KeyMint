"""Fetch the pinned OCR engine and models, then prepare the Rust build payload."""
import argparse
import gzip
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
from urllib.request import Request, urlopen
from zipfile import ZipFile

ENGINE_URL = (
    "https://github.com/RapidAI/RapidOcrOnnx/releases/download/1.2.3/"
    "windows-bin-vs2019-mt.7z"
)
ENGINE_HASH = "3f2d18c625d938c4d5297ec54c77b966f4ec284d4d5884c533e116836f84c8dc"
MODELS_HASH = "971d7d5f223a7a808662229df1ef69893809d8457d834e6373d3854bc1782cbf"
WHEEL = "rapidocr_onnxruntime-1.4.4-py3-none-any.whl"
ENGINE_MEMBER = "windows-bin-vs2019-mt/win-BIN-CPU-x64/RapidOcrOnnx.exe"
MODELS = [
    "ch_PP-OCRv4_det_infer.onnx",
    "ch_PP-OCRv4_rec_infer.onnx",
    "ch_ppocr_mobile_v2.0_cls_infer.onnx",
]
METADATA = Path(__file__).resolve().parent / "ocr-metadata"


def fetch(url):
    return urlopen(Request(url, headers={"User-Agent": "LumaSnap-build/0.8.2"}), timeout=60)


def download(url, path, digest):
    print(f"Downloading {path.name} ...", flush=True)
    with fetch(url) as response, path.open("wb") as output:
        shutil.copyfileobj(response, output)
    if hashlib.sha256(path.read_bytes()).hexdigest() != digest:
        raise SystemExit(f"SHA-256 mismatch: {path.name}")


def compress(source, output):
    with output.open("wb") as file:
        with gzip.GzipFile(fileobj=file, mode="wb", filename="", mtime=0) as compressed:
            shutil.copyfileobj(source, compressed)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="Directory for the embedded OCR payload")
    parser.add_argument("--sevenzip", help="Optional path to the 7z executable")
    args = parser.parse_args()
    output = args.output.resolve()
    tool = args.sevenzip or shutil.which("7z") or shutil.which("7zz")
    if not tool and not shutil.which("tar"):
        parser.error("Install 7-Zip or use a system tar that supports 7z archives.")

    with tempfile.TemporaryDirectory() as work:
        work = Path(work)
        archive = work / "RapidOcrOnnx.7z"
        download(ENGINE_URL, archive, ENGINE_HASH)
        with fetch("https://pypi.org/pypi/rapidocr-onnxruntime/1.4.4/json") as response:
            release = json.load(response)
        wheel_url = next(asset["url"] for asset in release["urls"] if asset["filename"] == WHEEL)
        wheel = work / WHEEL
        download(wheel_url, wheel, MODELS_HASH)
        engine = work / ENGINE_MEMBER
        if tool:
            command = [tool, "x", "-y", f"-o{work}", str(archive), ENGINE_MEMBER]
        else:
            command = ["tar", "-xf", str(archive), "-C", str(work), ENGINE_MEMBER]
        try:
            subprocess.run(command, check=True)
        except subprocess.CalledProcessError as error:
            raise SystemExit("Unable to extract the engine. Install 7-Zip and pass --sevenzip.") from error

        output.mkdir(parents=True, exist_ok=True)
        with engine.open("rb") as source:
            compress(source, output / "RapidOcrOnnx.exe.gz")
        with ZipFile(wheel) as files:
            for name in MODELS:
                with files.open(f"rapidocr_onnxruntime/models/{name}") as source:
                    compress(source, output / (name + ".gz"))
        with (METADATA / "ppocr_keys_v1.txt").open("rb") as source:
            compress(source, output / "ppocr_keys_v1.txt.gz")
        with (output / "licenses.txt").open("wb") as notices:
            for license_file in sorted((METADATA / "licenses").glob("*.txt")):
                notices.write(b"\n\n--- " + license_file.name.encode("ascii") + b" ---\n\n")
                notices.write(license_file.read_bytes())
    print(f"OCR payload ready at {output}")


if __name__ == "__main__":
    main()
