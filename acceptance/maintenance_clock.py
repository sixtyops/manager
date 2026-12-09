"""Run the Python target with an adjustable event-loop clock."""

import asyncio
import sys
from pathlib import Path

import uvicorn


def main():
    host, port, clock_file = sys.argv[1:]
    clock = Path(clock_file)

    class MaintenanceLoop(asyncio.SelectorEventLoop):
        def time(self):
            return super().time() + int(clock.read_text())

    sys.path.insert(0, str(Path.cwd()))
    config = uvicorn.Config("updater.app:app", host=host, port=int(port))
    with asyncio.Runner(loop_factory=MaintenanceLoop) as runner:
        runner.run(uvicorn.Server(config).serve())


if __name__ == "__main__":
    main()
