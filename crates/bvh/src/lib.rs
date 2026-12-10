use std::{
    fs::File,
    io::{BufReader, Read, Write},
};

use bvh::{
    aabb::{Aabb, Bounded},
    bounding_hierarchy::BHShape,
    bvh::Bvh as SubBvh,
    ray::Ray,
};
use flate2::{bufread::GzDecoder, write::GzEncoder, Compression};
use glam::{Affine3A, EulerRot, Quat, Vec3};
use serde::{de::Error, Deserialize, Serialize};

const EPSILON: f32 = 1e-3;

fn vertex_from_index(vertices: &[[f32; 3]], index: u16) -> [f32; 3] {
    let index = usize::from(index);
    vertices[index]
}

fn triangle_to_aabb(v1: [f32; 3], v2: [f32; 3], v3: [f32; 3]) -> Aabb<f32, 3> {
    Aabb::with_bounds(
        [
            v1[0].min(v2[0]).min(v3[0]),
            v1[1].min(v2[1]).min(v3[1]),
            v1[2].min(v2[2]).min(v3[2]),
        ]
        .into(),
        [
            v1[0].max(v2[0]).max(v3[0]),
            v1[1].max(v2[1]).max(v3[1]),
            v1[2].max(v2[2]).max(v3[2]),
        ]
        .into(),
    )
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Triangle {
    indices: [u16; 3],
    node_index: usize,
}

impl From<[u16; 3]> for Triangle {
    fn from(indices: [u16; 3]) -> Self {
        Triangle {
            indices,
            node_index: 0,
        }
    }
}

struct TriangleAabb {
    aabb: Aabb<f32, 3>,
    node_index: usize,
    triangle_index: usize,
}

impl Bounded<f32, 3> for TriangleAabb {
    fn aabb(&self) -> Aabb<f32, 3> {
        self.aabb
    }
}

impl BHShape<f32, 3> for TriangleAabb {
    fn set_bh_node_index(&mut self, node_index: usize) {
        self.node_index = node_index;
    }

    fn bh_node_index(&self) -> usize {
        self.node_index
    }
}

fn generate_bvh(vertices: &[[f32; 3]], triangles: &mut [Triangle]) -> SubBvh<f32, 3> {
    let mut aabbs: Vec<TriangleAabb> = triangles
        .iter()
        .enumerate()
        .map(|(index, triangle)| TriangleAabb {
            aabb: triangle_to_aabb(
                vertices[triangle.indices[0] as usize],
                vertices[triangle.indices[1] as usize],
                vertices[triangle.indices[2] as usize],
            ),
            node_index: triangle.node_index,
            triangle_index: index,
        })
        .collect();
    let bvh = SubBvh::build(&mut aabbs);

    aabbs.iter().for_each(|aabb| {
        triangles[aabb.triangle_index].node_index = aabb.node_index;
    });

    bvh
}

#[derive(Clone, Debug)]
struct BakedTriangle {
    indices: [u16; 3],
    aabb: Aabb<f32, 3>,
}

impl Bounded<f32, 3> for BakedTriangle {
    fn aabb(&self) -> Aabb<f32, 3> {
        self.aabb
    }
}

#[derive(Deserialize)]
struct BvhTemplateData {
    vertices: Vec<[f32; 3]>,
    triangles: Vec<Triangle>,
    bvh: SubBvh<f32, 3>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(from = "BvhTemplateData")]
pub struct BvhTemplate {
    bvh: SubBvh<f32, 3>,
    vertices: Vec<[f32; 3]>,
    triangles: Vec<Triangle>,

    #[serde(skip)]
    baked_triangles: Vec<BakedTriangle>,
}

impl BvhTemplate {
    pub fn new(vertices: Vec<[f32; 3]>, triangles: Vec<[u16; 3]>) -> Self {
        let mut triangles: Vec<Triangle> = triangles
            .iter()
            .map(|triangle| Triangle::from(*triangle))
            .collect();

        let bvh = generate_bvh(&vertices, &mut triangles);
        let baked_triangles: Vec<BakedTriangle> = triangles
            .iter()
            .map(|triangle| BakedTriangle {
                indices: triangle.indices,
                aabb: triangle_to_aabb(
                    vertex_from_index(&vertices, triangle.indices[0]),
                    vertex_from_index(&vertices, triangle.indices[1]),
                    vertex_from_index(&vertices, triangle.indices[2]),
                ),
            })
            .collect();

        BvhTemplate {
            bvh,
            vertices,
            triangles,
            baked_triangles,
        }
    }
}

impl From<BvhTemplateData> for BvhTemplate {
    fn from(data: BvhTemplateData) -> Self {
        let baked_triangles = data
            .triangles
            .iter()
            .map(|triangle| BakedTriangle {
                indices: triangle.indices,
                aabb: triangle_to_aabb(
                    vertex_from_index(&data.vertices, triangle.indices[0]),
                    vertex_from_index(&data.vertices, triangle.indices[1]),
                    vertex_from_index(&data.vertices, triangle.indices[2]),
                ),
            })
            .collect();

        BvhTemplate {
            bvh: data.bvh,
            vertices: data.vertices,
            triangles: data.triangles,
            baked_triangles,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct BvhInstanceData {
    bvh_index: usize,
    pos: [f32; 3],
    rot: [f32; 3],
    scale: f32,
    aabb: Aabb<f32, 3>,
    node_index: usize,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(from = "BvhInstanceData")]
pub struct BvhInstance {
    bvh_index: usize,
    pos: [f32; 3],
    rot: [f32; 3],
    scale: f32,
    aabb: Aabb<f32, 3>,
    node_index: usize,

    #[serde(skip)]
    global_to_local: Affine3A,
}

impl BvhInstance {
    pub fn new(
        bvh_index: usize,
        pos: [f32; 3],
        rot: [f32; 3],
        scale: f32,
        global_triangles: impl Iterator<Item = [[f32; 3]; 3]>,
    ) -> Self {
        BvhInstanceData {
            bvh_index,
            pos,
            rot,
            scale,
            aabb: global_triangles
                .map(|triangle| triangle_to_aabb(triangle[0], triangle[1], triangle[2]))
                .fold(Aabb::empty(), |acc, next| acc.join(&next)),
            node_index: 0,
        }
        .into()
    }
}

impl From<BvhInstanceData> for BvhInstance {
    fn from(value: BvhInstanceData) -> BvhInstance {
        let rotation = Quat::from_euler(EulerRot::YXZ, value.rot[0], value.rot[1], value.rot[2]);
        let translation = Vec3::from(value.pos);
        let scale = Vec3::splat(value.scale);

        let local_to_global =
            Affine3A::from_scale_rotation_translation(scale, rotation, translation);
        let global_to_local = local_to_global.inverse();

        BvhInstance {
            bvh_index: value.bvh_index,
            pos: value.pos,
            rot: value.rot,
            scale: value.scale,
            aabb: value.aabb,
            node_index: value.node_index,
            global_to_local,
        }
    }
}

impl Bounded<f32, 3> for BvhInstance {
    fn aabb(&self) -> Aabb<f32, 3> {
        self.aabb
    }
}

impl BHShape<f32, 3> for BvhInstance {
    fn set_bh_node_index(&mut self, node_index: usize) {
        self.node_index = node_index;
    }

    fn bh_node_index(&self) -> usize {
        self.node_index
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Bvh {
    root: SubBvh<f32, 3>,
    templates: Vec<BvhTemplate>,
    instances: Vec<BvhInstance>,

    #[serde(skip)]
    aabb: Aabb<f32, 3>,
}

impl Bvh {
    pub fn new(templates: Vec<BvhTemplate>, mut instances: Vec<BvhInstance>) -> Self {
        Bvh {
            aabb: instances
                .iter()
                .fold(Aabb::empty(), |acc, instance| acc.join(&instance.aabb())),
            root: SubBvh::build(&mut instances),
            templates,
            instances,
        }
    }

    pub fn has_line_of_sight(&self, start: [f32; 3], end: [f32; 3]) -> bool {
        let start_vec = Vec3::from(start);
        let end_vec = Vec3::from(end);
        let delta = end_vec - start_vec;

        // Only perform expensive sqrt() when necessary
        let global_max_distance_sq = delta.length_squared();
        if global_max_distance_sq < EPSILON * EPSILON {
            return true;
        }

        let ray = Ray::new(start.into(), delta.normalize().to_array().into());

        for bvh_instance in self.root.traverse(&ray, &self.instances) {
            let Some(bvh_template) = self.templates.get(bvh_instance.bvh_index) else {
                continue;
            };

            let relative_start = bvh_instance.global_to_local.transform_point3(start_vec);
            let relative_end = bvh_instance.global_to_local.transform_point3(end_vec);

            let local_delta = relative_end - relative_start;
            let relative_max_distance_sq = local_delta.length_squared();

            if relative_max_distance_sq < EPSILON * EPSILON {
                continue;
            }

            let relative_ray = Ray::new(
                relative_start.to_array().into(),
                local_delta.normalize().to_array().into(),
            );
            let relative_max_distance = relative_max_distance_sq.sqrt();

            for triangle in bvh_template
                .bvh
                .traverse(&relative_ray, &bvh_template.baked_triangles)
            {
                let v1 = vertex_from_index(&bvh_template.vertices, triangle.indices[0]).into();
                let v2 = vertex_from_index(&bvh_template.vertices, triangle.indices[1]).into();
                let v3 = vertex_from_index(&bvh_template.vertices, triangle.indices[2]).into();

                let intersection = relative_ray.intersects_triangle(&v1, &v2, &v3);
                if intersection.distance >= 0.0 && intersection.distance <= relative_max_distance {
                    return false;
                }
            }
        }

        true
    }

    pub fn first_hit(&self, start: [f32; 3], end: [f32; 3]) -> Option<RayHit> {
        let start_vec = Vec3::from(start);
        let end_vec = Vec3::from(end);
        let length = (end_vec - start_vec).length();
        if length < EPSILON {
            return None;
        }

        let mut nearest: Option<RayHit> = None;
        for instance in self
            .root
            .traverse(&segment_aabb(start_vec, end_vec), &self.instances)
        {
            let Some(template) = self.templates.get(instance.bvh_index) else {
                continue;
            };

            let local_start = instance.global_to_local.transform_point3(start_vec);
            let local_end = instance.global_to_local.transform_point3(end_vec);
            let local_delta = local_end - local_start;
            let local_length = local_delta.length();
            if local_length < EPSILON {
                continue;
            }
            let ray = Ray::new(
                local_start.to_array().into(),
                (local_delta / local_length).to_array().into(),
            );

            for triangle in template.bvh.traverse(
                &segment_aabb(local_start, local_end),
                &template.baked_triangles,
            ) {
                let corners = triangle
                    .indices
                    .map(|index| Vec3::from(vertex_from_index(&template.vertices, index)));
                let hit = ray
                    .intersects_triangle(
                        &corners[0].to_array().into(),
                        &corners[1].to_array().into(),
                        &corners[2].to_array().into(),
                    )
                    .distance;
                if !(0.0..=local_length).contains(&hit) {
                    continue;
                }

                let distance = hit / local_length * length;
                if nearest.is_some_and(|best| best.distance <= distance) {
                    continue;
                }

                let local_normal = (corners[1] - corners[0]).cross(corners[2] - corners[0]);
                let mut normal = (instance.global_to_local.matrix3.transpose() * local_normal)
                    .normalize_or_zero();
                if normal.dot(end_vec - start_vec) > 0.0 {
                    normal = -normal;
                }
                nearest = Some(RayHit {
                    distance,
                    normal: normal.to_array(),
                });
            }
        }

        nearest
    }

    pub fn aabb(&self) -> Aabb<f32, 3> {
        self.aabb
    }
}

#[derive(Clone, Copy, Debug)]
pub struct RayHit {
    pub distance: f32,
    pub normal: [f32; 3],
}

fn segment_aabb(start: Vec3, end: Vec3) -> Aabb<f32, 3> {
    let margin = Vec3::splat(EPSILON);
    Aabb::with_bounds(
        (start.min(end) - margin).to_array().into(),
        (start.max(end) + margin).to_array().into(),
    )
}

const BVH_MAGIC: &[u8; 9] = b"OXIDE_BVH";

pub fn write_bvh(file: &mut File, bvh: &Bvh) -> Result<(), pot::Error> {
    file.write_all(BVH_MAGIC)?;

    file.write_all(&1u32.to_le_bytes())?;

    let serialized_bvh: Vec<u8> = pot::to_vec(bvh)?;
    let mut encoder = GzEncoder::new(file, Compression::best());
    Write::write_all(&mut encoder, &serialized_bvh)?;
    encoder.finish()?;
    Ok(())
}

pub fn read_bvh(file: &File) -> Result<Bvh, pot::Error> {
    let mut reader = BufReader::new(file);

    let mut magic_buf = [0u8; BVH_MAGIC.len()];
    reader.read_exact(&mut magic_buf)?;
    if &magic_buf != BVH_MAGIC {
        return Err(pot::Error::custom(format!(
            "Invalid magic header: expected '{}', got '{:?}'",
            String::from_utf8_lossy(BVH_MAGIC),
            String::from_utf8_lossy(&magic_buf)
        )));
    }

    let mut version_buf = [0u8; 4];
    reader.read_exact(&mut version_buf)?;
    let version = u32::from_le_bytes(version_buf);
    if version != 1 {
        return Err(pot::Error::custom(format!(
            "Unknown file version: {}",
            version
        )));
    }

    let mut decoder = GzDecoder::new(reader);
    let mut buffer = Vec::new();
    decoder.read_to_end(&mut buffer)?;
    pot::from_slice(&buffer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_bvh() -> Bvh {
        let vertices = vec![
            [0.0, 2.0, 0.0],
            [10.0, 2.0, 0.0],
            [10.0, 2.0, 10.0],
            [0.0, 2.0, 10.0],
            [5.0, 2.0, 0.0],
            [5.0, 6.0, 0.0],
            [5.0, 6.0, 10.0],
            [5.0, 2.0, 10.0],
        ];
        let triangles = vec![[0, 2, 1], [0, 3, 2], [4, 6, 5], [4, 7, 6]];
        let global_triangles: Vec<[[f32; 3]; 3]> = triangles
            .iter()
            .map(|triangle: &[u16; 3]| triangle.map(|index| vertices[usize::from(index)]))
            .collect();
        Bvh::new(
            vec![BvhTemplate::new(vertices, triangles)],
            vec![BvhInstance::new(
                0,
                [0.0; 3],
                [0.0; 3],
                1.0,
                global_triangles.into_iter(),
            )],
        )
    }

    #[test]
    fn test_a_downward_segment_finds_the_floor() {
        let hit = test_bvh()
            .first_hit([2.0, 5.0, 4.0], [2.0, -5.0, 4.0])
            .expect("the floor is under the segment");
        assert!((hit.distance - 3.0).abs() < 1e-3, "{hit:?}");
        assert!(hit.normal[1].abs() > 0.99 && hit.normal[1] > 0.0, "{hit:?}");
    }

    #[test]
    fn test_the_back_of_a_triangle_is_not_hit() {
        let bvh = test_bvh();
        assert!(bvh.first_hit([2.0, -5.0, 4.0], [2.0, 5.0, 4.0]).is_none());
        assert!(bvh.first_hit([8.0, 4.0, 5.0], [3.0, 4.0, 5.0]).is_none());
    }

    #[test]
    fn test_a_sideways_segment_finds_the_wall_and_its_normal() {
        let hit = test_bvh()
            .first_hit([3.0, 4.0, 5.0], [8.0, 4.0, 5.0])
            .expect("the wall is across the segment");
        assert!((hit.distance - 2.0).abs() < 1e-3, "{hit:?}");
        assert!(hit.normal[0] < -0.99, "the normal faces the start: {hit:?}");
    }

    #[test]
    fn test_a_segment_that_stops_short_finds_nothing() {
        let bvh = test_bvh();
        assert!(bvh.first_hit([3.0, 4.0, 5.0], [4.5, 4.0, 5.0]).is_none());
        assert!(bvh.first_hit([2.0, 5.0, 4.0], [2.0, 3.0, 4.0]).is_none());
    }

    #[test]
    fn test_the_first_of_two_surfaces_is_found() {
        let hit = test_bvh()
            .first_hit([1.0, 3.0, 5.0], [9.0, 1.0, 5.0])
            .expect("the wall comes first");
        assert!(hit.distance < 5.0, "{hit:?}");
    }
}
