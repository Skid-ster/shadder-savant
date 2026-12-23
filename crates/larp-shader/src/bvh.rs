//! The console GPU's ray-tracing node test, `image_bvh_intersect_ray` and
//! `image_bvh64_intersect_ray`: the node formats, the descriptor's bits, and
//! what the instruction returns for one ray and one node. The emitter
//! lowers the instruction (`emit/intersect.rs`).
//!
//! The instruction tests one ray against one 64-byte node of a bounding
//! volume hierarchy and returns four dwords. Traversal (the stack, instance
//! transforms, culling, the hit distance `numerator / denominator`) is the
//! program's own code.
//!
//! # Node pointers
//!
//! A node pointer's low three bits are the node's kind, the rest its byte
//! offset in 8-byte units: the node is at `(pointer >> 3) << 6` past the
//! base address of the descriptor (40 bits in dword 0 and the low byte of
//! dword 1, in 256-byte units). The 32-bit form takes a 32-bit pointer;
//! the 64-bit form a 64-bit one, with which a program uses one descriptor
//! with base 0 for every structure and adds `address >> 3` itself.
//!
//! | kind | node |
//! |---|---|
//! | 0-3 | triangle 0-3 of a triangle node |
//! | 4 | box node, 16-bit floats (64 bytes) |
//! | 5 | box node, 32-bit floats (128 bytes) |
//! | 6 | instance: not read by the instruction |
//! | 7 | procedural primitive: not read by the instruction |
//!
//! # Box nodes
//!
//! Four child pointers at bytes 0-15 (`0xffff_ffff`: none), then four
//! boxes, each minimum x y z, maximum x y z: 16-bit floats from byte 16
//! (12 bytes a box), or 32-bit floats from byte 16 (24 bytes a box; bytes
//! 112-127 are not read). The result is the pointers of the children whose
//! box the ray enters before its extent, nearest entry first when the
//! descriptor enables box sorting (bit 63), and `0xffff_ffff` for the rest.
//!
//! # Triangle nodes
//!
//! Five vertices of three 32-bit floats at bytes 0-59 and a dword at byte
//! 60 with one byte per triangle: bits 1:0 name the triangle's vertex that
//! barycentric I weighs, bits 3:2 the one J weighs (the builder stores an
//! input triangle's second vertex at the former, its third at the latter
//! and its first at the remaining one, so I and J are the weights of the
//! input triangle's second and third vertices). Triangle `k` of the node
//! uses the node's vertices [`TRIANGLE_VERTICES`]`[k]`. A program that
//! keeps fewer triangles in a node uses the bytes of the unused vertices
//! for its own data.
//!
//! With the descriptor's triangle return mode set (bit 120) the result is
//! the hit distance's numerator, its denominator, and the numerators of I
//! and J over the same denominator, as floats. The denominator is positive
//! for a triangle whose vertices run clockwise seen from the ray's origin
//! in a left-handed coordinate system. A miss returns +infinity, 1.0, 0, 0.
//! The ray's extent is not tested for triangles.
//!
//! # Where this comes from
//!
//! The node formats, the descriptor bits and the tests are those of the
//! public software emulation of this instruction in the open-source Vulkan
//! driver for this GPU family (box test and sorting network as there; the
//! triangle test is the watertight one it uses, Woop, Benthin and Wald,
//! JCGT 2013), and agree with what the title's own structure
//! builder writes and its trace programs read. Not known from either: how
//! the console rounds, which of two boxes entered at the same distance it
//! returns first, and what it returns for a ray exactly through an edge
//! (the lowering: a hit in both triangles of the edge) or for kinds 6 and 7
//! (the lowering: a triangle miss; the title's programs do not read it).

/// The result dword for a box the ray misses, or a child that is not there.
pub const NONE: u32 = 0xffff_ffff;

/// The node's vertices that make triangle 0-3, by the triangle's own
/// vertex numbers 0-2.
pub const TRIANGLE_VERTICES: [[u32; 3]; 4] = [[0, 1, 2], [1, 3, 2], [2, 3, 4], [2, 4, 0]];

/// Descriptor dword 1: boxes are returned nearest first.
pub const BOX_SORT: u32 = 1 << 31;
/// Descriptor dword 3: triangles return the numerators of I and J (clear:
/// a triangle id and a hit status, which nothing here produces).
pub const RETURN_BARYCENTRICS: u32 = 1 << 24;
/// Descriptor dword 3, bits 31:28: the descriptor's type, a ray-tracing
/// structure.
pub const DESCRIPTOR_TYPE: u32 = 8;

/// [`TRIANGLE_VERTICES`] of triangle `k` in four bits each, vertex 0 lowest
/// (as the public descriptions of the format give it: 0x210, 0x231, 0x432,
/// 0x042).
pub fn vertex_map(k: u32) -> u32 {
    let v = TRIANGLE_VERTICES[(k & 3) as usize];
    v[0] | v[1] << 4 | v[2] << 8
}

/// What a triangle the ray misses returns.
pub const MISS: [f32; 4] = [f32::INFINITY, 1.0, 0.0, 0.0];

/// How far the box test pushes out the far end of a ray's span through a
/// box, relative to its size: `2 I3u` with `I3u = 3u / (1 - 3u)` and
/// `u = 2^-24`, which bounds the rounding of the subtraction, the
/// multiplication and the comparison the span's ends come from (Ize,
/// "Robust BVH Ray Traversal", JCGT 2013). Ported from larp-more-better.
pub const FAR_SLACK: f32 = 3.576_279_5e-7;

/// The box test of one box as the lowering does it (`emit/intersect.rs`
/// `bvh_boxes`), op for op in single precision: the distance the ray
/// enters the box at if it meets the box before `extent`, else `None`.
/// Ported from larp-more-better (bvh.rs).
pub fn box_entry(
    min: [f32; 3],
    max: [f32; 3],
    origin: [f32; 3],
    inverse: [f32; 3],
    extent: f32,
) -> Option<f32> {
    let (mut near, mut far) = ([0.0f32; 3], [0.0f32; 3]);
    for a in 0..3 {
        let inverse = inverse[a].max(-f32::MAX).min(f32::MAX);
        let low = (min[a] - origin[a]) * inverse;
        let high = (max[a] - origin[a]) * inverse;
        near[a] = low.min(high);
        far[a] = low.max(high);
    }
    let enter = near[0].max(near[1]).max(near[2]);
    let leave = far[0].min(far[1]).min(far[2]);
    let leave = leave + leave.abs() * FAR_SLACK;
    let from = enter.max(0.0);
    (leave >= from && enter < extent && !min[0].is_nan()).then_some(enter)
}

/// The box test of one whole node as the lowering does it (`emit/intersect.rs`
/// `bvh_boxes`), op for op in single precision: the four child pointers whose
/// box the ray enters before its extent, nearest entry first when `sort`
/// (equal entries keep the sorting network's order), [`NONE`] for the rest.
/// A box whose minimum x is NaN is switched off, and a box that hits but whose
/// child is [`NONE`] keeps [`NONE`] as its pointer (as the instruction does).
pub fn box_node(
    children: [u32; 4],
    boxes: [[f32; 6]; 4],
    origin: [f32; 3],
    inverse: [f32; 3],
    extent: f32,
    sort: bool,
) -> [u32; 4] {
    let mut ids = [NONE; 4];
    let mut distances = [f32::INFINITY; 4];
    for n in 0..4 {
        let b = boxes[n];
        if let Some(enter) = box_entry(
            [b[0], b[1], b[2]],
            [b[3], b[4], b[5]],
            origin,
            inverse,
            extent,
        ) {
            ids[n] = children[n];
            distances[n] = enter;
        }
    }
    if sort {
        for (a, b) in [(0, 1), (2, 3), (0, 2), (1, 3), (1, 2)] {
            if distances[b] < distances[a] {
                distances.swap(a, b);
                ids.swap(a, b);
            }
        }
    }
    ids
}

/// The box test in f64, without the f32 rounding the shader has and without
/// [`FAR_SLACK`]: the distance at which the ray enters the box if it meets it
/// in front of the origin and before `extent`, else `None`. The independent
/// reference [`box_node`] is checked against.
pub fn box_oracle_entry(
    min: [f64; 3],
    max: [f64; 3],
    origin: [f64; 3],
    inverse: [f64; 3],
    extent: f64,
) -> Option<f64> {
    let (mut near, mut far) = ([0.0f64; 3], [0.0f64; 3]);
    for a in 0..3 {
        let low = (min[a] - origin[a]) * inverse[a];
        let high = (max[a] - origin[a]) * inverse[a];
        near[a] = low.min(high);
        far[a] = low.max(high);
    }
    let enter = near[0].max(near[1]).max(near[2]);
    let leave = far[0].min(far[1]).min(far[2]);
    (leave >= enter.max(0.0) && enter < extent).then_some(enter)
}

/// [`box_node`] from [`box_oracle_entry`]: the same child pointers, sorted by
/// the exact entry distance when `sort` (a stable child order for equal ones).
pub fn box_node_oracle(
    children: [u32; 4],
    boxes: [[f32; 6]; 4],
    origin: [f32; 3],
    inverse: [f32; 3],
    extent: f32,
    sort: bool,
) -> [u32; 4] {
    let mut out = [NONE; 4];
    let mut hits: Vec<(f64, usize)> = Vec::new();
    for n in 0..4 {
        let b = boxes[n];
        let entry = box_oracle_entry(
            [f64::from(b[0]), f64::from(b[1]), f64::from(b[2])],
            [f64::from(b[3]), f64::from(b[4]), f64::from(b[5])],
            origin.map(f64::from),
            inverse.map(f64::from),
            f64::from(extent),
        );
        if let Some(d) = entry {
            out[n] = children[n];
            hits.push((d, n));
        }
    }
    if sort {
        hits.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        out = [NONE; 4];
        for (k, &(_, n)) in hits.iter().enumerate() {
            out[k] = children[n];
        }
    }
    out
}

/// The triangle test of one node as the lowering does it (`emit/intersect.rs`
/// `bvh_triangle`), op for op in single precision: four result dwords, the hit
/// distance's numerator, the denominator, and the numerators of the weights I
/// and J, or [`MISS`] (the distance is `t / det`).
pub fn triangle_entry(
    corners: [[f32; 3]; 3],
    origin: [f32; 3],
    direction: [f32; 3],
    inverse: [f32; 3],
) -> [f32; 4] {
    let p: [[f32; 3]; 3] =
        std::array::from_fn(|k| std::array::from_fn(|c| corners[k][c] - origin[c]));
    // The ray's largest axis becomes z; the other two keep the winding.
    let size = direction.map(f32::abs);
    let (xy, xz, yz) = (size[0] >= size[1], size[0] >= size[2], size[1] >= size[2]);
    let z0 = xy && xz;
    let z1 = !xy && yz;
    let pick = |q: [f32; 3], n: usize| {
        if z0 {
            q[n % 3]
        } else if z1 {
            q[(1 + n) % 3]
        } else {
            q[(2 + n) % 3]
        }
    };
    let backwards = pick(direction, 0) < 0.0;
    let axes = |q: [f32; 3]| {
        let (x, y) = (pick(q, 1), pick(q, 2));
        [
            if backwards { y } else { x },
            if backwards { x } else { y },
            pick(q, 0),
        ]
    };
    let d = axes(direction);
    let sz = pick(inverse, 0);
    let (sx, sy) = (d[0] * sz, d[1] * sz);
    let sheared: [[f32; 3]; 3] = std::array::from_fn(|k| {
        let r = axes(p[k]);
        [r[0] - sx * r[2], r[1] - sy * r[2], sz * r[2]]
    });
    let [[ax, ay, az], [bx, by, bz], [cx, cy, cz]] = sheared;
    let u = cx * by - cy * bx;
    let v = ax * cy - ay * cx;
    let w = bx * ay - by * ax;
    let behind = u < 0.0 || v < 0.0 || w < 0.0;
    let before = u > 0.0 || v > 0.0 || w > 0.0;
    let inside = !(behind && before);
    let det = (v + w) + u;
    let t = (u * az + v * bz) + w * cz;
    let front = det > 0.0 && t >= 0.0;
    let back = det < 0.0 && t <= 0.0;
    let hit = inside && (front || back);
    let out = [t, det, v, w];
    std::array::from_fn(|n| if hit { out[n] } else { MISS[n] })
}

/// What the triangle test means, independently of how the lowering computes
/// it: in f64, the ray's distance to the triangle's plane and the three
/// barycentric weights of the node's vertices 0, 1, 2 (summing to 1), for a
/// ray not parallel to the plane (`None` there or for a degenerate triangle).
/// A hit needs `t >= 0` and every weight `>= 0`; the shader's `inside` is
/// exactly that non-strict test, since its three cross products share one
/// denominator's sign.
pub fn triangle_oracle(
    corners: [[f32; 3]; 3],
    origin: [f32; 3],
    direction: [f32; 3],
) -> Option<[f64; 4]> {
    let p: [[f64; 3]; 3] = corners.map(|v| v.map(f64::from));
    let o = origin.map(f64::from);
    let d = direction.map(f64::from);
    let sub = |a: [f64; 3], b: [f64; 3]| [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
    let cross = |a: [f64; 3], b: [f64; 3]| {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    };
    let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let n = cross(sub(p[1], p[0]), sub(p[2], p[0]));
    let denom = dot(d, n);
    if denom == 0.0 || !denom.is_finite() {
        return None;
    }
    let t = dot(sub(p[0], o), n) / denom;
    let at = [o[0] + t * d[0], o[1] + t * d[1], o[2] + t * d[2]];
    let nn = dot(n, n);
    if !(nn > 0.0) {
        return None;
    }
    let w0 = dot(cross(sub(p[1], at), sub(p[2], at)), n) / nn;
    let w1 = dot(cross(sub(p[2], at), sub(p[0], at)), n) / nn;
    Some([t, w0, w1, 1.0 - w0 - w1])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The box test without the far slack: the code as it was before the
    /// port, kept here so the test shows what the slack buys.
    fn box_entry_plain(
        min: [f32; 3],
        max: [f32; 3],
        origin: [f32; 3],
        inverse: [f32; 3],
        extent: f32,
    ) -> Option<f32> {
        let (mut near, mut far) = ([0.0f32; 3], [0.0f32; 3]);
        for a in 0..3 {
            let inverse = inverse[a].max(-f32::MAX).min(f32::MAX);
            let low = (min[a] - origin[a]) * inverse;
            let high = (max[a] - origin[a]) * inverse;
            near[a] = low.min(high);
            far[a] = low.max(high);
        }
        let enter = near[0].max(near[1]).max(near[2]);
        let leave = far[0].min(far[1]).min(far[2]);
        let from = enter.max(0.0);
        (leave >= from && enter < extent && !min[0].is_nan()).then_some(enter)
    }

    /// A ray that grazes a box exactly at a corner: the far end rounds just
    /// below the near end, so the plain test loses the hit and the slacked
    /// one keeps it (Ize, JCGT 2013).
    #[test]
    fn box_entry_keeps_a_grazing_hit_the_plain_test_loses() {
        // x: far = 1.5000001 - 0.5 = 1.0000001; y: near = 1.0000002;
        // z: far = 1.0000001. leave = 1.0000001 < enter = 1.0000002 by
        // one ulp, which the slack covers.
        let (min, max) = ([0.0, 1.000_000_2, 0.0], [1.500_000_1, 5.0, 1.000_000_1]);
        let (origin, inverse) = ([0.5, 0.0, 0.0], [1.0; 3]);
        assert_eq!(box_entry_plain(min, max, origin, inverse, 10.0), None);
        assert!(box_entry(min, max, origin, inverse, 10.0).is_some());
    }

    /// The slack only ever widens the span: every hit the plain test finds,
    /// the slacked test finds too.
    #[test]
    fn box_entry_keeps_every_plain_hit() {
        let mut seed = 0x1234_5678u32;
        let mut next = move || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) as f32 / 16_777_216.0 * 4.0 - 2.0
        };
        for _ in 0..10_000 {
            let o = [next().abs(), next().abs(), next().abs()];
            let lo = [next(), next(), next()];
            let hi = [
                lo[0] + next().abs() + 1e-3,
                lo[1] + next().abs() + 1e-3,
                lo[2] + next().abs() + 1e-3,
            ];
            let inv = [next(), next(), next()];
            if let Some(plain) = box_entry_plain(lo, hi, o, inv, 100.0) {
                assert_eq!(
                    box_entry(lo, hi, o, inv, 100.0),
                    Some(plain),
                    "{lo:?} {hi:?} {o:?} {inv:?}"
                );
            }
        }
    }

    /// A small deterministic generator in [-2, 2): the same sequence every
    /// run, so a failure names a case that can be reproduced.
    fn next(seed: &mut u32) -> f32 {
        *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        ((*seed >> 8) as f32 / 16_777_216.0) * 4.0 - 2.0
    }

    /// `(distance, I, J)` of a triangle result that hit, from its dwords.
    fn parts(r: [f32; 4]) -> Option<(f32, f32, f32)> {
        let (t, det) = (r[0], r[1]);
        if det == 0.0 || !t.is_finite() || !det.is_finite() {
            return None;
        }
        Some((t / det, r[2] / det, r[3] / det))
    }

    /// Seeded rays through, beside and away from seeded triangles: where the
    /// f64 oracle is clearly inside, the emitted test must hit at the same
    /// distance and barycentrics; where it is clearly outside or behind, the
    /// emitted test must miss. Rays within 1e-3 of an edge are counted and
    /// left out (the console's edge answer is not known; `bvh.rs:65-67`).
    #[test]
    fn triangle_entry_agrees_with_the_oracle_on_seeded_rays() {
        let mut seed = 0x9e37_79b9u32;
        let (mut hits, mut misses, mut edges) = (0, 0, 0);
        for case in 0..4000 {
            let a = [next(&mut seed), next(&mut seed), next(&mut seed)];
            let b = [
                a[0] + next(&mut seed),
                a[1] + next(&mut seed),
                a[2] + next(&mut seed),
            ];
            let c = [
                a[0] + next(&mut seed),
                a[1] + next(&mut seed),
                a[2] + next(&mut seed),
            ];
            let (mut p, mut q) = (next(&mut seed), next(&mut seed));
            if case % 2 == 0 {
                // Inside: fold into the unit triangle.
                p = p.abs() % 1.0;
                q = q.abs() % 1.0;
                if p + q > 1.0 {
                    p = 1.0 - p;
                    q = 1.0 - q;
                }
            }
            let target = [
                a[0] + (b[0] - a[0]) * p + (c[0] - a[0]) * q,
                a[1] + (b[1] - a[1]) * p + (c[1] - a[1]) * q,
                a[2] + (b[2] - a[2]) * p + (c[2] - a[2]) * q,
            ];
            let origin = [
                next(&mut seed) * 3.0,
                next(&mut seed) * 3.0,
                next(&mut seed) * 3.0,
            ];
            let direction = [
                target[0] - origin[0],
                target[1] - origin[1],
                target[2] - origin[2],
            ];
            if direction.iter().any(|d| *d == 0.0) {
                continue;
            }
            let inverse = direction.map(|d| 1.0 / d);
            let Some([t, w0, w1, w2]) = triangle_oracle([a, b, c], origin, direction) else {
                continue;
            };
            let least = w0.min(w1).min(w2);
            if least.abs() < 1e-3 {
                edges += 1;
                continue;
            }
            let emitted = triangle_entry([a, b, c], origin, direction, inverse);
            if t >= 0.0 && least >= 0.0 {
                hits += 1;
                let Some((distance, i, j)) = parts(emitted) else {
                    panic!(
                        "oracle hit, emitted miss: {a:?} {b:?} {c:?} {origin:?} {direction:?} -> {emitted:?}"
                    );
                };
                let scale = t.abs().max(1.0);
                assert!(
                    (f64::from(distance) - t).abs() <= 1e-3 * scale,
                    "distance {distance} vs {t}: {a:?} {b:?} {c:?} {origin:?} {direction:?}"
                );
                assert!(
                    (f64::from(i) - w1).abs() <= 2e-3,
                    "I {i} vs {w1}: {a:?} {b:?} {c:?} {origin:?} {direction:?}"
                );
                assert!(
                    (f64::from(j) - w2).abs() <= 2e-3,
                    "J {j} vs {w2}: {a:?} {b:?} {c:?} {origin:?} {direction:?}"
                );
            } else {
                misses += 1;
                assert_eq!(
                    emitted, MISS,
                    "oracle miss, emitted hit: {a:?} {b:?} {c:?} {origin:?} {direction:?}"
                );
            }
        }
        assert!(hits > 500, "only {hits} clear hits");
        assert!(misses > 500, "only {misses} clear misses");
        assert!(edges < 500, "{edges} edge cases");
    }

    /// Seeded boxes and rays: every box the f64 oracle enters before the
    /// extent, the f32 node test (which is conservative by `FAR_SLACK`) must
    /// return too, and in sorted mode with well-separated entries in the same
    /// order. A grazing box may be an extra hit in f32; those are counted.
    #[test]
    fn box_node_agrees_with_the_oracle_on_seeded_boxes() {
        let mut seed = 0x51ed_270bu32;
        let children = [0x11u32, 0x22, 0x33, 0x44];
        let (mut hits, mut extras, mut cases) = (0, 0, 0);
        for _ in 0..2000 {
            let boxes: [[f32; 6]; 4] = std::array::from_fn(|_| {
                let lo = [next(&mut seed), next(&mut seed), next(&mut seed)];
                let size = [
                    next(&mut seed).abs() + 0.1,
                    next(&mut seed).abs() + 0.1,
                    next(&mut seed).abs() + 0.1,
                ];
                [
                    lo[0],
                    lo[1],
                    lo[2],
                    lo[0] + size[0],
                    lo[1] + size[1],
                    lo[2] + size[2],
                ]
            });
            let origin = [
                next(&mut seed) * 4.0,
                next(&mut seed) * 4.0,
                next(&mut seed) * 4.0,
            ];
            let target = [next(&mut seed), next(&mut seed), next(&mut seed)];
            let direction = [
                target[0] - origin[0],
                target[1] - origin[1],
                target[2] - origin[2],
            ];
            if direction.iter().any(|d| *d == 0.0) {
                continue;
            }
            let inverse = direction.map(|d| 1.0 / d);
            let extent = 20.0;
            let entries: Vec<(f64, u32)> = (0..4)
                .filter_map(|n| {
                    let b = boxes[n];
                    box_oracle_entry(
                        [b[0] as f64, b[1] as f64, b[2] as f64],
                        [b[3] as f64, b[4] as f64, b[5] as f64],
                        origin.map(f64::from),
                        inverse.map(f64::from),
                        f64::from(extent),
                    )
                    .map(|d| (d, children[n]))
                })
                .collect();
            if entries.is_empty() {
                continue;
            }
            // Ties make the network's order unknowable; skip them.
            if entries
                .windows(2)
                .any(|w| (w[0].0 - w[1].0).abs() < 1e-3 * w[0].0.abs().max(1.0))
            {
                continue;
            }
            cases += 1;
            hits += entries.len();
            let emitted = box_node(children, boxes, origin, inverse, extent, true);
            let sorted: Vec<u32> = box_node_oracle(children, boxes, origin, inverse, extent, true)
                .iter()
                .copied()
                .filter(|&i| i != NONE)
                .collect();
            for (_, id) in &entries {
                assert!(
                    emitted.contains(id),
                    "oracle hit {id:#x} missing from {emitted:x?}: {boxes:?} {origin:?} {direction:?}"
                );
            }
            let kept: Vec<u32> = emitted
                .iter()
                .copied()
                .filter(|i| sorted.contains(i))
                .collect();
            assert_eq!(kept, sorted, "order: {boxes:?} {origin:?} {direction:?}");
            extras += emitted
                .iter()
                .filter(|i| **i != NONE && !sorted.contains(i))
                .count();
            // Unsorted: the same child in each child's own slot.
            let unsorted = box_node(children, boxes, origin, inverse, extent, false);
            let unsorted_oracle = box_node_oracle(children, boxes, origin, inverse, extent, false);
            for n in 0..4 {
                if unsorted_oracle[n] != NONE {
                    assert_eq!(
                        unsorted[n], unsorted_oracle[n],
                        "slot {n}: {boxes:?} {origin:?} {direction:?}"
                    );
                }
            }
        }
        assert!(cases > 200, "only {cases} cases");
        assert!(hits > 500, "only {hits} oracle hits");
        assert!(
            extras * 20 <= hits,
            "{extras} f32-only hits against {hits} oracle hits"
        );
    }
}
