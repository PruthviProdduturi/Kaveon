//! Two-dimensional measurements and point predicates. Z is not part of
//! planar topology. Polygon rings are closed by the shape parser.
use super::{Point, shapes::Shape};

fn same(a: Point, b: Point) -> bool {
    a.x == b.x && a.y == b.y
}

fn distance(a: Point, b: Point) -> f64 {
    super::linear::hypot(b.x - a.x, b.y - a.y)
}

pub(super) fn length(line: &[Point]) -> f64 {
    // A floating-point iterator sum starts with negative zero for an empty line.
    line.windows(2)
        .fold(0.0, |sum, s| sum + distance(s[0], s[1]))
}

// The signed double area of a triangle. Recover the rounding error in
// the second product for points nearly collinear with a segment.
fn orient(a: Point, b: Point, p: Point) -> f64 {
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let (px, py) = (p.x - a.x, p.y - a.y);
    let product = dy * px;
    dx.mul_add(py, -product) - dy.mul_add(px, -product)
}

// Canonical order is planar. Move entire vertices so elevations travel
// with their coordinates. Normalization never simplifies a line or ring.
pub(super) fn normalize(mut shape: Shape) -> Shape {
    use std::cmp::Ordering;

    fn compare(a: &Point, b: &Point) -> Ordering {
        // A total order is required even for text geometries containing NaN.
        let axis = |x: f64, y: f64| {
            x.partial_cmp(&y)
                .unwrap_or_else(|| x.is_nan().cmp(&y.is_nan()))
        };
        b.empty
            .cmp(&a.empty)
            .then_with(|| axis(a.x, b.x))
            .then_with(|| axis(a.y, b.y))
    }

    fn sequence(a: &[Point], b: &[Point]) -> Ordering {
        a.iter()
            .zip(b)
            .map(|(p, q)| compare(p, q))
            .find(|c| !c.is_eq())
            .unwrap_or_else(|| a.len().cmp(&b.len()))
    }

    fn counterclockwise(vertices: &[Point]) -> bool {
        // Look at a highest point instead of summing products of large
        // absolute coordinates. For a flat top, the upper edge runs left.
        let n = vertices.len();
        let mut top = None;
        for i in 0..n {
            let prev = (i + n - 1) % n;
            if vertices[i].y > vertices[prev].y
                && top.is_none_or(|j: usize| vertices[i].y >= vertices[j].y)
            {
                top = Some(i);
            }
        }
        let Some(top) = top else { return false };
        let peak = vertices[top];
        let prev = vertices[(top + n - 1) % n];
        let Some(&next) = vertices[top + 1..]
            .iter()
            .chain(&vertices[..top])
            .find(|&&p| !same(p, peak))
        else {
            return false;
        };
        if next.y == peak.y {
            next.x < peak.x
        } else {
            orient(prev, peak, next) > 0.0
        }
    }

    match &mut shape {
        Shape::Point(_) => {}
        Shape::MultiPoint(points, _) => points.sort_by(compare),
        Shape::Line(points, _) => {
            if points
                .iter()
                .zip(points.iter().rev())
                .map(|(a, b)| compare(a, b))
                .find(|c| !c.is_eq())
                == Some(Ordering::Greater)
            {
                points.reverse();
            }
        }
        Shape::Polygon(rings, _) => {
            for (index, ring) in rings.iter_mut().enumerate() {
                let Some((closing, vertices)) = ring.split_last_mut() else {
                    continue;
                };
                let Some((first, _)) = vertices
                    .iter()
                    .enumerate()
                    .min_by(|(_, a), (_, b)| compare(a, b))
                else {
                    continue;
                };
                vertices.rotate_left(first);
                *closing = vertices[0];
                if counterclockwise(vertices) != (index != 0) {
                    ring.reverse();
                }
            }
            if let Some((_, holes)) = rings.split_first_mut() {
                holes.sort_by(|a, b| sequence(a, b));
            }
        }
    }
    shape
}

// Two distinct coordinates are returned in the reference coordinate set's
// bucket order, with input order breaking ties. Larger sets use ring order.
fn coordinate_bucket(p: Point) -> u32 {
    let hash = |v: f64| {
        let bits = v.to_bits();
        (bits ^ (bits >> 32)) as u32
    };
    let key = (17u32 * 37)
        .wrapping_add(hash(p.x))
        .wrapping_mul(37)
        .wrapping_add(hash(p.y));
    (key ^ (key >> 16)) & 15
}

// Andrew's monotone chain. Sort by latitude then longitude so the clockwise
// ring starts at the lowest vertex, breaking ties at the leftmost vertex.
pub(super) fn convex_hull(shape: Shape) -> Shape {
    let srid = shape.srid();
    let mut vertices = match shape {
        Shape::Point(_) => return shape,
        Shape::Line(ref points, _) | Shape::MultiPoint(ref points, _)
            if points.iter().all(|p| p.empty) =>
        {
            return shape;
        }
        Shape::Line(points, _) | Shape::MultiPoint(points, _) => points,
        Shape::Polygon(rings, _) => rings.into_iter().flatten().collect(),
    };
    vertices.retain(|p| !p.empty);
    let Some(&first) = vertices.first() else {
        return Shape::Polygon(Vec::new(), srid);
    };
    let Some(&second) = vertices.iter().find(|&&p| !same(first, p)) else {
        return Shape::Point(first);
    };
    if vertices.iter().all(|&p| same(first, p) || same(second, p)) {
        let mut ends = vec![first, second];
        if coordinate_bucket(second) < coordinate_bucket(first) {
            ends.swap(0, 1);
        }
        return Shape::Line(ends, srid);
    }
    vertices.sort_by(|a, b| {
        let cmp = |x: f64, y: f64| {
            if x == y {
                std::cmp::Ordering::Equal
            } else {
                x.total_cmp(&y)
            }
        };
        cmp(a.y, b.y).then_with(|| cmp(a.x, b.x))
    });
    vertices.dedup_by(|a, b| same(*a, *b));
    let mut hull = Vec::with_capacity(vertices.len() + 1);
    for reverse in [false, true] {
        let base = hull.len();
        for i in 0..vertices.len() {
            let p = vertices[if reverse { vertices.len() - 1 - i } else { i }];
            while hull.len() >= base + 2 {
                let n = hull.len();
                if orient(hull[n - 2], hull[n - 1], p) < 0.0 {
                    break;
                }
                hull.pop();
            }
            hull.push(p);
        }
        hull.pop();
    }
    if hull.len() == 2 {
        Shape::Line(hull, srid)
    } else {
        hull.push(hull[0]);
        Shape::Polygon(vec![hull], srid)
    }
}

fn ring_area2(ring: &[Point]) -> f64 {
    ring.windows(2).map(|s| orient(ring[0], s[0], s[1])).sum()
}

pub(super) fn area(shape: &Shape) -> f64 {
    let Shape::Polygon(rings, _) = shape else {
        return 0.0;
    };
    let Some((shell, holes)) = rings.split_first() else {
        return 0.0;
    };
    holes.iter().fold(ring_area2(shell).abs(), |a, hole| {
        a - ring_area2(hole).abs()
    }) * 0.5
}

// The centroid of a collapsed polygon is the length-weighted centroid of
// its boundary. If every segment has zero length, use the remaining points.
fn line_centroid<'a>(lines: impl Iterator<Item = &'a [Point]>, srid: i32) -> Option<Point> {
    let (mut x, mut y, mut total) = (0., 0., 0.);
    let (mut px, mut py, mut count) = (0., 0., 0.);
    for line in lines {
        let Some(first) = line.first() else { continue };
        px += first.x;
        py += first.y;
        count += 1.;
        for s in line.windows(2) {
            let weight = distance(s[0], s[1]);
            x += weight * ((s[0].x + s[1].x) * 0.5);
            y += weight * ((s[0].y + s[1].y) * 0.5);
            total += weight;
        }
    }
    if count == 0. {
        return None;
    }
    if total == 0. {
        (x, y, total) = (px, py, count);
    }
    Some(Point {
        x: x / total,
        y: y / total,
        srid,
        ..Point::default()
    })
}

/// Pick a label anchor on a nonempty planar geometry.
pub(super) fn surface_point(shape: &Shape) -> Option<Point> {
    let srid = shape.srid();
    match shape {
        Shape::Point(p) => (!p.empty).then_some(*p),
        Shape::MultiPoint(points, _) | Shape::Line(points, _) => {
            let center = centroid(shape)?;
            let candidates = if matches!(shape, Shape::Line(..)) && points.len() > 2 {
                &points[1..points.len() - 1]
            } else {
                &points[..]
            };
            candidates
                .iter()
                .filter(|p| !p.empty)
                .min_by(|a, b| distance(**a, center).total_cmp(&distance(**b, center)))
                .map(|p| Point { srid, ..*p })
        }
        Shape::Polygon(rings, _) => {
            let shell = rings.first()?;
            let first = *shell.first()?;
            let (mut low, mut high) = (first.y, first.y);
            for p in shell {
                low = low.min(p.y);
                high = high.max(p.y);
            }
            // Choose a horizontal cut between vertex levels near the middle
            // of the shell. Include holes when finding the two levels.
            let mid = low.midpoint(high);
            for p in rings.iter().flatten() {
                if p.y <= mid {
                    low = low.max(p.y);
                } else {
                    high = high.min(p.y);
                }
            }
            let y = low.midpoint(high);
            let mut xs = Vec::new();
            for edge in rings.iter().flat_map(|ring| ring.windows(2)) {
                let (a, b) = (edge[0], edge[1]);
                if (a.y > y) != (b.y > y) {
                    let x = if a.x == b.x {
                        a.x
                    } else {
                        a.x + (y - a.y) / ((b.y - a.y) / (b.x - a.x))
                    };
                    xs.push(x);
                }
            }
            // The even-odd rule pairs crossings into interior spans. Keep
            // the leftmost widest span, or a vertex for a collapsed shell.
            xs.sort_unstable_by(f64::total_cmp);
            let mut best = Point { srid, ..first };
            let mut width = 0.;
            for span in xs.as_chunks::<2>().0 {
                let w = span[1] - span[0];
                if w > width {
                    width = w;
                    best = Point {
                        x: span[0].midpoint(span[1]),
                        y,
                        srid,
                        ..Point::default()
                    };
                }
            }
            Some(best)
        }
    }
}

pub(super) fn centroid(shape: &Shape) -> Option<Point> {
    match shape {
        Shape::Point(p) => (!p.empty).then_some(*p),
        Shape::MultiPoint(points, srid) => {
            let (mut x, mut y, mut count) = (0., 0., 0.);
            for p in points.iter().filter(|p| !p.empty) {
                x += p.x;
                y += p.y;
                count += 1.;
            }
            (count > 0.).then(|| Point {
                x: x / count,
                y: y / count,
                srid: *srid,
                ..Point::default()
            })
        }
        Shape::Line(points, srid) => line_centroid(std::iter::once(points.as_slice()), *srid),
        Shape::Polygon(rings, srid) => {
            let origin = *rings.first()?.first()?;
            let (mut x, mut y, mut total) = (0., 0., 0.);
            // Triangulate relative to the shell origin to keep small polygons
            // accurate even when the coordinates have large common offsets.
            for (i, ring) in rings.iter().enumerate() {
                let sign = ring_area2(ring).signum() * if i == 0 { 1. } else { -1. };
                for s in ring.windows(2) {
                    let weight = sign * orient(origin, s[0], s[1]);
                    x += weight * ((s[0].x - origin.x) + (s[1].x - origin.x));
                    y += weight * ((s[0].y - origin.y) + (s[1].y - origin.y));
                    total += weight;
                }
            }
            if total == 0. {
                return line_centroid(rings.iter().map(Vec::as_slice), *srid);
            }
            Some(Point {
                x: origin.x + x / (3. * total),
                y: origin.y + y / (3. * total),
                srid: *srid,
                ..Point::default()
            })
        }
    }
}

fn in_bounds(a: Point, b: Point, p: Point) -> bool {
    (a.x.min(b.x)..=a.x.max(b.x)).contains(&p.x) && (a.y.min(b.y)..=a.y.max(b.y)).contains(&p.y)
}

fn on_segment(a: Point, b: Point, p: Point) -> bool {
    in_bounds(a, b, p) && orient(a, b, p) == 0.
}

fn crosses(a: Point, b: Point, c: Point, d: Point) -> bool {
    let opposite = |x: f64, y: f64| (x > 0. && y < 0.) || (x < 0. && y > 0.);
    on_segment(a, b, c)
        || on_segment(a, b, d)
        || on_segment(c, d, a)
        || on_segment(c, d, b)
        || (opposite(orient(a, b, c), orient(a, b, d))
            && opposite(orient(c, d, a), orient(c, d, b)))
}

pub(super) fn segments_intersect(a: Point, b: Point, c: Point, d: Point) -> bool {
    crosses(a, b, c, d)
}

pub(super) fn is_simple(points: &[Point]) -> bool {
    // Ignore repeated consecutive vertices. Adjacent segments may share
    // their endpoint, but doubling back along the same edge is not simple.
    let segments: Vec<_> = points.windows(2).filter(|s| !same(s[0], s[1])).collect();
    let closed = points.len() > 1 && same(points[0], points[points.len() - 1]);
    let mut order: Vec<_> = (0..segments.len()).collect();
    let min_x = |i: usize| segments[i][0].x.min(segments[i][1].x);
    order.sort_unstable_by(|&i, &j| min_x(i).total_cmp(&min_x(j)));
    for (k, &i) in order.iter().enumerate() {
        let (a, b) = (segments[i][0], segments[i][1]);
        for &j in &order[k + 1..] {
            if min_x(j) > a.x.max(b.x) {
                break;
            }
            let (c, d) = (segments[j][0], segments[j][1]);
            if a.y.max(b.y) < c.y.min(d.y) || c.y.max(d.y) < a.y.min(b.y) {
                continue;
            }
            if i.abs_diff(j) == 1 || (closed && i.abs_diff(j) == segments.len() - 1) {
                let (left, right) = if same(b, c) { (a, d) } else { (b, c) };
                if on_segment(a, b, right) || on_segment(c, d, left) {
                    return false;
                }
            } else if crosses(a, b, c, d) {
                return false;
            }
        }
    }
    true
}

#[derive(PartialEq)]
enum Location {
    Outside,
    Boundary,
    Inside,
}

fn ring_location(ring: &[Point], p: Point) -> Location {
    let mut inside = false;
    for s in ring.windows(2) {
        let (a, b) = (s[0], s[1]);
        if on_segment(a, b, p) {
            return Location::Boundary;
        }
        // Half-open vertical intervals count a ray through a vertex once.
        if (a.y > p.y) != (b.y > p.y) && (orient(a, b, p) > 0.) == (b.y > a.y) {
            inside = !inside;
        }
    }
    if inside {
        Location::Inside
    } else {
        Location::Outside
    }
}

fn locate(shape: &Shape, p: Point) -> Location {
    use Location::*;
    if p.empty {
        return Outside;
    }
    match shape {
        Shape::Point(q) => {
            if !q.empty && same(*q, p) {
                Inside
            } else {
                Outside
            }
        }
        Shape::MultiPoint(points, _) => {
            if points.iter().any(|&q| !q.empty && same(p, q)) {
                Inside
            } else {
                Outside
            }
        }
        Shape::Line(line, _) => {
            let (Some(&first), Some(&last)) = (line.first(), line.last()) else {
                return Outside;
            };
            if same(first, p) || same(last, p) {
                return if same(first, last) { Inside } else { Boundary };
            }
            if line.windows(2).any(|s| on_segment(s[0], s[1], p)) {
                Inside
            } else {
                Outside
            }
        }
        Shape::Polygon(rings, _) => {
            let Some((shell, holes)) = rings.split_first() else {
                return Outside;
            };
            let shell_location = ring_location(shell, p);
            if shell_location != Inside {
                return shell_location;
            }
            for hole in holes {
                match ring_location(hole, p) {
                    Inside => return Outside,
                    Boundary => return Boundary,
                    Outside => {}
                }
            }
            Inside
        }
    }
}

pub(super) fn contains_point(shape: &Shape, p: Point) -> bool {
    locate(shape, p) == Location::Inside
}

pub(super) fn intersects_point(shape: &Shape, p: Point) -> bool {
    locate(shape, p) != Location::Outside
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surface_point_avoids_holes_and_prefers_interior_vertices() {
        let ring = |a, b| vec![p(a, a), p(a, b), p(b, b), p(b, a), p(a, a)];
        let area = Shape::Polygon(vec![ring(0., 10.), ring(2., 8.)], 4326);
        let point = surface_point(&area).unwrap();
        assert_eq!(
            point,
            Point {
                srid: 4326,
                ..p(1., 5.)
            }
        );
        assert!(contains_point(&area, point));
        assert_eq!(surface_point(&Shape::Polygon(vec![], 0)), None);
        assert_eq!(
            surface_point(&Shape::Line(vec![p(0., 0.), p(1., 1.), p(0., 0.)], 0)),
            Some(p(1., 1.))
        );
        assert_eq!(
            surface_point(&Shape::MultiPoint(vec![p(1., 1.), p(2., 2.)], 0)),
            Some(p(1., 1.))
        );
    }

    fn p(x: f64, y: f64) -> Point {
        Point {
            x,
            y,
            ..Point::default()
        }
    }

    #[test]
    fn holes_subtract_in_either_direction_and_both_boundaries_intersect() {
        let shell = vec![p(0., 0.), p(6., 0.), p(6., 6.), p(0., 6.), p(0., 0.)];
        let mut hole = vec![p(1., 1.), p(3., 1.), p(3., 3.), p(1., 3.), p(1., 1.)];
        for _ in 0..2 {
            let polygon = Shape::Polygon(vec![shell.clone(), hole.clone()], 4326);
            assert_eq!(area(&polygon), 32.);
            assert_eq!(
                centroid(&polygon),
                Some(Point {
                    srid: 4326,
                    ..p(3.125, 3.125)
                })
            );
            assert!(contains_point(&polygon, p(4., 1.)));
            assert!(!intersects_point(&polygon, p(2., 2.)));
            assert!(!intersects_point(&polygon, p(7., 1.)));
            for pt in [p(0., 0.), p(0., 2.), p(1., 1.), p(1., 2.)] {
                assert!(!contains_point(&polygon, pt));
                assert!(intersects_point(&polygon, pt));
            }
            hole.reverse();
        }
    }

    #[test]
    fn line_centroid_and_endpoint_topology() {
        let points = vec![p(0., 0.), p(2., 0.), p(2., 2.)];
        assert_eq!(length(&points), 4.);
        let line = Shape::Line(points.clone(), 0);
        assert_eq!(centroid(&line), Some(p(1.5, 0.5)));
        assert!(contains_point(&line, p(2., 0.)));
        assert!(!contains_point(&line, p(0., 0.)));
        assert!(intersects_point(&line, p(0., 0.)));
        let mut ring = points;
        ring.push(p(0., 0.));
        assert!(is_simple(&ring));
        assert!(contains_point(&Shape::Line(ring, 0), p(0., 0.)));
    }

    #[test]
    fn line_simplicity_distinguishes_repeats_from_crossings_and_overlaps() {
        let a = p(0., 0.);
        let b = p(2., 0.);
        assert!(is_simple(&[a, a, b, b, p(3., 0.)]));
        assert!(!is_simple(&[a, b, a]));
        assert!(!is_simple(&[a, b, p(1., 0.)]));
        assert!(!is_simple(&[a, p(2., 2.), p(0., 2.), b]));
        assert!(!is_simple(&[a, b, p(1., 1.), p(1., 0.)]));
    }

    #[test]
    fn multipoint_centroid_counts_duplicates_and_skips_empty_members() {
        let a = p(1., 2.);
        let empty = Point {
            empty: true,
            ..Point::default()
        };
        let shape = Shape::MultiPoint(vec![a, empty, a, p(4., 5.)], 4326);
        assert_eq!(
            centroid(&shape),
            Some(Point {
                srid: 4326,
                ..p(2., 3.)
            })
        );
        assert_eq!(area(&shape), 0.);
        assert!(contains_point(&shape, a));
        assert!(!intersects_point(&shape, p(2., 3.)));
        assert!(!intersects_point(&shape, p(0., 0.)));
        assert_eq!(centroid(&Shape::MultiPoint(vec![], 0)), None);
    }

    #[test]
    fn hull_orders_vertices_and_preserves_srid() {
        let a = p(0., 0.);
        let b = p(0., 2.);
        let c = p(2., 2.);
        let d = p(2., 0.);
        let input = Shape::MultiPoint(vec![c, b, p(1., 1.), a, d, p(0., 1.), a], 4326);
        let expected = Shape::Polygon(vec![vec![a, b, c, d, a]], 4326);
        assert_eq!(convex_hull(input), expected);
        assert_eq!(convex_hull(expected.clone()), expected);
    }

    #[test]
    fn hull_distinguishes_empty_singleton_and_collinear_inputs() {
        for empty in [
            Shape::Line(vec![], 0),
            Shape::Polygon(vec![], 0),
            Shape::MultiPoint(vec![], 0),
        ] {
            assert_eq!(convex_hull(empty.clone()), empty);
        }
        let a = p(3., 1.);
        let b = p(1., 3.);
        assert_eq!(convex_hull(Shape::Line(vec![a, a], 0)), Shape::Point(a));
        assert_eq!(
            convex_hull(Shape::Line(vec![b, p(2., 2.), a, b], 0)),
            Shape::Line(vec![a, b], 0)
        );
        assert_eq!(
            convex_hull(Shape::Line(vec![p(1., 4.), p(5., 3.)], 0)),
            Shape::Line(vec![p(5., 3.), p(1., 4.)], 0)
        );
    }

    #[test]
    fn empty_and_collapsed_shapes() {
        let empty = Point {
            empty: true,
            ..Point::default()
        };
        for shape in [
            Shape::Line(vec![], 0),
            Shape::Point(empty),
            Shape::Polygon(vec![], 0),
        ] {
            assert_eq!(centroid(&shape), None);
            assert_eq!(area(&shape), 0.);
            assert!(!intersects_point(&shape, p(0., 0.)));
        }
        let a = p(1., 0.);
        let zero = Shape::Line(vec![a, a], 0);
        assert_eq!(centroid(&zero), Some(a));
        assert!(contains_point(&zero, a));
        assert!(!intersects_point(&zero, empty));
        let flat = Shape::Polygon(vec![vec![p(0., 0.), a, p(2., 0.), p(0., 0.)]], 0);
        assert_eq!(centroid(&flat), Some(a));
        assert!(intersects_point(&flat, a));
        assert!(!contains_point(&flat, a));
    }
}
