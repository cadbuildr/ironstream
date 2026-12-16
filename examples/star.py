"""Star: custom polygon. A CADbuildr Foundation doc example."""
from cadbuildr.foundation import *
import numpy as np


def get_star(inside_radius=20, outside_radius=40, num_points=5, height=10):
    # initialize the component
    star = Part()
    # Create a Sketch from XY Plane
    s = Sketch(star.xy())
    # Start point
    start_x, start_y = outside_radius, 0
    s.pencil.move(start_x, start_y)

    # draw a star
    angle = 0
    for i in range(num_points):
        angle += np.pi / num_points
        s.pencil.line_to(inside_radius * np.cos(angle), inside_radius * np.sin(angle))
        angle += np.pi / num_points
        if i != num_points - 1:
            s.pencil.line_to(
                outside_radius * np.cos(angle), outside_radius * np.sin(angle)
            )

    e = Extrusion(s.pencil.get_closed_polygon(), height)
    star.add_operation(e)
    star.paint("yellow")
    return star


show(get_star())
