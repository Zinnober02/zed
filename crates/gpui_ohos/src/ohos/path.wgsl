// Path rasterisation: GPUI bins a path into tiles of monotone quadratic curves
// and the fragment shader accumulates each curve's winding along the pixel's
// leftward and upward rays. Coverage is the winding distance weighted by the
// nearest crossing, following Slug.
//
// Each tile is one quad, so the tile's own fields ride on the vertex. Its curve
// list does not: a tile can list many curves and the fragment shader indexes them
// per pixel, which only a storage buffer can serve.

struct PathCurve {
    p0: vec2<f32>,
    p1: vec2<f32>,
    a: vec2<f32>,
    b: vec2<f32>,
    sign: f32,
    pad: u32,
}

@group(0) @binding(0) var<storage, read> curves: array<PathCurve>;

struct VertexIn {
    @location(0) position: vec2<f32>,
    @location(1) curve_box: vec4<f32>,
    @location(2) color: vec4<f32>,
    @location(3) reference: vec2<f32>,
    @location(4) curve_start: u32,
    @location(5) curve_count: u32,
    @location(6) backdrop: i32,
    @location(7) even_odd: u32,
}

struct VertexOut {
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(flat) curve_box: vec4<f32>,
    @location(1) @interpolate(flat) color: vec4<f32>,
    @location(2) @interpolate(flat) reference: vec2<f32>,
    @location(3) @interpolate(flat) curve_start: u32,
    @location(4) @interpolate(flat) curve_count: u32,
    @location(5) @interpolate(flat) backdrop: i32,
    @location(6) @interpolate(flat) even_odd: u32,
}

@vertex
fn vs_main(input: VertexIn) -> VertexOut {
    var output: VertexOut;
    output.position = vec4<f32>(input.position, 0.0, 1.0);
    output.curve_box = input.curve_box;
    output.color = input.color;
    output.reference = input.reference;
    output.curve_start = input.curve_start;
    output.curve_count = input.curve_count;
    output.backdrop = input.backdrop;
    output.even_odd = input.even_odd;
    return output;
}

// Solves a*t^2 + b*t + c = 0 for the root in [0, 1] on a monotone piece.
fn monotone_quadratic_root(a: f32, b: f32, c: f32, direction: f32) -> f32 {
    let discriminant = max(b * b - 4.0 * a * c, 0.0);
    let denominator = b + direction * sqrt(discriminant);
    if (denominator == 0.0) {
        return 0.0;
    }
    return clamp(-2.0 * c / denominator, 0.0, 1.0);
}

// Accumulates the curve's winding along the pixel's leftward and upward rays.
// Like Slug, a crossing within half a pixel of the centre counts fractionally.
fn add_curve_winding(curve: PathCurve, centre: vec2<f32>,
                     winding: ptr<function, vec2<f32>>,
                     weight: ptr<function, vec2<f32>>) {
    let min_x = min(curve.p0.x, curve.p1.x);
    let max_x = max(curve.p0.x, curve.p1.x);

    if (curve.p0.y <= centre.y && centre.y < curve.p1.y) {
        if (max_x <= centre.x - 0.5) {
            (*winding).x += curve.sign;
        } else {
            let t = monotone_quadratic_root(curve.a.y, curve.b.y, curve.p0.y - centre.y, 1.0);
            let x = (curve.a.x * t + curve.b.x) * t + curve.p0.x;
            let distance = centre.x - x;
            (*winding).x += curve.sign * clamp(distance + 0.5, 0.0, 1.0);
            (*weight).x = max((*weight).x, clamp(1.0 - 2.0 * abs(distance), 0.0, 1.0));
        }
    }

    if (min_x <= centre.x && centre.x < max_x) {
        let direction = select(-1.0, 1.0, curve.p1.x > curve.p0.x);
        if (curve.p1.y <= centre.y - 0.5) {
            (*winding).y -= curve.sign * direction;
        } else if (curve.p0.y < centre.y + 0.5) {
            let t = monotone_quadratic_root(curve.a.x, curve.b.x, curve.p0.x - centre.x, direction);
            let y = (curve.a.y * t + curve.b.y) * t + curve.p0.y;
            let distance = centre.y - y;
            (*winding).y -= curve.sign * direction * clamp(distance + 0.5, 0.0, 1.0);
            (*weight).y = max((*weight).y, clamp(1.0 - 2.0 * abs(distance), 0.0, 1.0));
        }
    }
}

// The backdrop gives the unlisted curves' winding along a leftward ray from the
// tile's reference corner. Because paths are closed, chains of unlisted curves
// can only begin or end where a listed curve does, so the winding at the pixel
// is the backdrop corrected for each listed endpoint between ray and pixel.
fn correct_for_endpoint(endpoint: vec2<f32>, step: f32, reference: vec2<f32>,
                        centre: vec2<f32>, winding: ptr<function, vec2<f32>>) {
    if (endpoint.x <= reference.x) {
        (*winding).x -= step * (f32(endpoint.y <= centre.y) - f32(endpoint.y <= reference.y));
    }
    if (endpoint.y <= reference.y && endpoint.x <= centre.x) {
        (*winding).y += step;
    }
}

@fragment
fn fs_main(input: VertexOut) -> @location(0) vec4<f32> {
    let centre = floor(input.position.xy) + 0.5;
    // Outside the curves' bounding box nothing crosses between there and here, so
    // the tile's own winding already decides the pixel.
    if (any(centre < input.curve_box.xy) || any(centre > input.curve_box.zw)) {
        return input.color;
    }

    var winding = vec2<f32>(f32(input.backdrop));
    var weight = vec2<f32>(0.0);
    var index = 0u;
    loop {
        if (index >= input.curve_count) {
            break;
        }
        let curve = curves[input.curve_start + index];
        if (min(curve.p0.x, curve.p1.x) >= centre.x + 0.5) {
            break;
        }
        if (curve.p0.y < centre.y + 0.5) {
            add_curve_winding(curve, centre, &winding, &weight);
            correct_for_endpoint(curve.p0, curve.sign, input.reference, centre, &winding);
            correct_for_endpoint(curve.p1, -curve.sign, input.reference, centre, &winding);
        }
        index = index + 1u;
    }

    var coverage = max(abs(dot(winding, weight)) / max(weight.x + weight.y, 1.0 / 65536.0),
                       min(abs(winding.x), abs(winding.y)));
    if (input.even_odd != 0u) {
        coverage = 1.0 - abs(1.0 - fract(coverage * 0.5) * 2.0);
    } else {
        coverage = clamp(coverage, 0.0, 1.0);
    }

    if (coverage == 0.0) {
        return vec4<f32>(0.0);
    }
    return vec4<f32>(input.color.rgb, input.color.a * coverage);
}
