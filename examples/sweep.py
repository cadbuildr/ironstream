"""Sweep: profile along a spline. A CADbuildr Foundation doc example."""
from cadbuildr.foundation import *


class SweepSpline(Part):
    def __init__(self):
        s = Sketch(self.xy())
        profile = Circle(s.origin, 3)
        path = Spline3D(
            points=[
                Point3D(0, 0, 0),
                Point3D(20, 10, 30),
                Point3D(40, -5, 60),
                Point3D(60, 15, 90),
            ]
        )
        self.add_operation(Sweep(profile=profile, path=path))


show(SweepSpline())
