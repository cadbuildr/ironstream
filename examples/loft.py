"""Loft: section skinning. A CADbuildr Foundation doc example."""
from cadbuildr.foundation import *


class LoftBasic(Part):
    def __init__(self):
        pf = PlaneFactory()
        p0 = self.xy()
        p1 = pf.get_parallel_plane(p0, 30)
        p2 = pf.get_parallel_plane(p0, 60)
        s0 = Sketch(p0)
        s1 = Sketch(p1)
        s2 = Sketch(p2)
        c0 = Circle(s0.origin, 20)
        c1 = Circle(s1.origin, 10)
        c2 = Circle(s2.origin, 25)
        self.add_operation(Loft(shapes=[c0, c1, c2]))


show(LoftBasic())
