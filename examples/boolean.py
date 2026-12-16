"""Boolean: BSP CSG booleans. A CADbuildr Foundation doc example."""
from cadbuildr.foundation import (  # pragma: allowlist secret
    Part,
    Sketch,
    Point,
    Line,
    Polygon,
    Circle,
    Extrusion,
    show,
)


class LinePlaneCubeWithSideCylinders(Part):
    """Cube with one cylinder extruded from each side face.

    Demonstrates Line.extrusion_plane(...) / Line.get_extrusion_plane(...)
    to derive an oriented sketch plane from:
    - line direction (plane X axis)
    - extrusion direction hint (plane Y axis)
    """

    def __init__(self, cube_size: float = 20.0, side_radius: float = 2.0, side_depth: float = 3.0):
        super().__init__()

        # Base cube from XY sketch.
        base_sketch = Sketch(self.xy())
        p1 = Point(base_sketch, 0.0, 0.0)
        p2 = Point(base_sketch, cube_size, 0.0)
        p3 = Point(base_sketch, cube_size, cube_size)
        p4 = Point(base_sketch, 0.0, cube_size)
        square = Polygon([Line(p1, p2), Line(p2, p3), Line(p3, p4), Line(p4, p1)])
        self.add_operation(Extrusion(square, cube_size))

        # Four side edges of the top perimeter in XY coordinates.
        # The extrusion direction is +Z, so each line defines a vertical side face plane.
        side_edges = [
            Line(Point(base_sketch, 0.0, 0.0), Point(base_sketch, cube_size, 0.0)),
            Line(Point(base_sketch, cube_size, 0.0), Point(base_sketch, cube_size, cube_size)),
            Line(Point(base_sketch, cube_size, cube_size), Point(base_sketch, 0.0, cube_size)),
            Line(Point(base_sketch, 0.0, cube_size), Point(base_sketch, 0.0, 0.0)),
        ]

        for idx, edge in enumerate(side_edges):
            side_plane = edge.extrusion_plane(
                extrusion_direction=[0.0, 0.0, 1.0],
                name=f"side_plane_{idx}",
            )
            side_sketch = Sketch(side_plane)

            # Circle centered halfway on the edge and halfway up cube height.
            circle_center = Point(side_sketch, cube_size / 2.0, cube_size / 2.0)
            circle = Circle(circle_center, side_radius)
            # Extrude along side-plane normal (outward/inward depending on edge orientation).
            self.add_operation(Extrusion(circle, side_depth))


show(LinePlaneCubeWithSideCylinders())
