from pathlib import Path
from sysconfig import get_platform

from setuptools import setup
from setuptools.command.bdist_wheel import bdist_wheel


class AxionWheel(bdist_wheel):
    def finalize_options(self):
        if get_platform() != "linux-x86_64":
            raise RuntimeError("Axion currently packages a Linux x86-64 executable")
        if not Path("src/axion/bin/axion").is_file():
            raise RuntimeError("Build the Axion executable with bindings/pack.nu first")
        super().finalize_options()
        self.root_is_pure = False

    def get_tag(self):
        return "py3", "none", "linux_x86_64"


setup(cmdclass={"bdist_wheel": AxionWheel})
