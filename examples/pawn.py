"""Chess pawn: arcs + lathe. A CADbuildr Foundation doc example."""
from cadbuildr.foundation import Part, Sketch, Lathe, Axis, Line, Point, show


class Pawn(Part):
    def __init__(self):
        axis, shape = self.get_sketch()
        # do the lathe.
        self.add_operation(Lathe(shape, axis))

    def get_sketch(self, debug=False):
        sketch = Sketch(self.xz())

        # Base
        sketch.pencil.line_to(15, 0)
        sketch.pencil.line(0, 3)
        sketch.pencil.line(-2, 2)
        sketch.pencil.arc(-3, 8.97, -6)
        sketch.pencil.line(0, 1)
        sketch.pencil.arc(-2, 2, -2)

        # Body
        sketch.pencil.arc(-3, 24.06, 50)
        sketch.pencil.arc(1, 3.26, -2)
        sketch.pencil.arc_to(0, 60, -9)

        shape = sketch.pencil.get_closed_shape()
        axis = Axis(Line(Point(sketch, 0, 0), Point(sketch, 0, 10)))

        if debug:
            return sketch

        return axis, shape


show(Pawn())
