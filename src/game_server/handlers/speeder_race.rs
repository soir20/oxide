use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, VecDeque},
    convert::identity,
    io::{Cursor, Read},
    iter,
    ops::{Deref, DerefMut, Range},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use glam::{FloatExt, Vec2, Vec3, Vec3Swizzles};
use kiddo::{immutable::float::kdtree::ImmutableKdTree, SquaredEuclidean};
use oxide_bvh::Bvh;
use packet_serialize::DeserializePacket;
use rand::{rngs::SmallRng, seq::SliceRandom, Rng, SeedableRng};
use serde::{Deserialize, Deserializer};

use crate::{
    config::merge_config_dir,
    config::Angle,
    debug,
    game_server::{
        handlers::{
            character::{
                default_spawn_animation_id, Character, MinigameMatchmakingGroup, MinigameStatus,
            },
            minigame::{
                handle_minigame_packet_write, MinigameCountdown, MinigameRemovePlayerResult,
                MinigameStopwatch, SharedMinigameTypeData,
            },
            normalize_angle,
            unique_guid::{player_guid, speeder_race_npc_guid},
        },
        packets::{
            item::{BaseAttachmentGroup, WieldType},
            minigame::{MinigameHeader, ScoreEntry, ScoreType},
            player_update::{AddNpc, Hostility, Icon, PhysicsState, SetAnimation},
            speeder_race::{
                SpeederRaceAddSpeeder, SpeederRaceAudioConfig, SpeederRaceBoostPadDefinition,
                SpeederRaceBoostPadGroupActivateRequest, SpeederRaceBoostPadGroupActivateResponse,
                SpeederRaceBoostPreset, SpeederRaceCameraConfig, SpeederRaceClientGameStateChanged,
                SpeederRaceClientState, SpeederRaceClientUpdateSpeeder, SpeederRaceConfig,
                SpeederRaceForceTrigger, SpeederRaceForceTriggerMode, SpeederRaceHeader,
                SpeederRaceOpCode, SpeederRaceOptionalEffect, SpeederRacePhysicsConfig,
                SpeederRaceRemoveSpeeder, SpeederRaceResetSpeeder, SpeederRaceRunScript,
                SpeederRaceScript, SpeederRaceScriptActor, SpeederRaceScriptEffect,
                SpeederRaceScriptStep, SpeederRaceScriptStepType, SpeederRaceScriptTrigger,
                SpeederRaceSelectSpeeder, SpeederRaceServerGameStateChanged,
                SpeederRaceServerState, SpeederRaceServerUpdateSpeeder, SpeederRaceSetMultiplayer,
                SpeederRaceSpeederConfig, SpeederRaceSpeederList, SpeederRaceSpeederListEntry,
                SpeederRaceStatus, SpeederRaceTailConfig, SpeederRaceUpdatePlayerRaceStatus,
            },
            tunnel::TunneledPacket,
            GamePacket, Pos, Pos3, Target,
        },
        Broadcast, GameServer, ProcessPacketError, ProcessPacketErrorType,
    },
    info, ConfigError,
};

const COUNTDOWN: Duration = Duration::from_secs(4);
const PHYSICS_STEP: Duration = Duration::from_nanos(1_000_000_000 / 60);
const PHYSICS_STEP_SECONDS: f32 = 1.0 / 60.0;
const UPDATE_SECONDS: f32 = 0.006;
const CONTACT_LIFETIME_SECONDS: f32 = 0.2;
const SPEED_CAP_FALL_KMH_PER_SECOND: f32 = 40.0;
const SPEEDOMETER_ARC_FRACTION: f32 = 0.96;
const SHOW_NAME_ID: i32 = -1;
const CENTER_WHEEL_RADIUS: f32 = 0.1;
const HULL_MARGIN: f32 = 0.04;
const INERTIA_MARGIN_COUNT: f32 = 3.0;
const CONTACT_ERROR_REDUCTION: f32 = 0.2;
const CONTACT_POINT_TOLERANCE: f32 = 0.02;
const YAW_STEP_FACTOR: f32 = 0.75;
const MIN_PUSH_STEER: f32 = 0.01;
const WHEEL_SIDE_CORRECTION: f32 = 0.2;
const ASSIST_TIER: u32 = 0;
const UNBOOSTED_CHAIN_STEP: u32 = 0;

fn min_hit_interval() -> Duration {
    Duration::from_secs_f32(CONTACT_LIFETIME_SECONDS / 2.0)
}

const KMH_PER_METERS_PER_SECOND: f32 = 3.6;
const KMH_PER_MPH: f32 = 1.609_344;

const MAX_CONFIG_SECONDS: f32 = 86_400.0;
const MAX_CONFIG_MPH: f32 = 10_000.0;
const MAX_CONFIG_CHAIN_STEP: u32 = 255;

const NPC_GROUND_PROBE_OFFSETS: [Vec2; 3] =
    [Vec2::ZERO, Vec2::new(0.01, 0.01), Vec2::new(-0.01, -0.01)];
const NPC_MIN_LEDGE_HEIGHT: f32 = 1.0;
const NPC_WALL_CAST_FRACTIONS: [f32; 3] = [0.0, 0.5, 1.0];

const POS_TREE_SEARCH_MARGIN: f32 = 0.01;
const POS_TREE_SEARCH_FRACTION: f32 = 0.00001;
const MAX_ROAD_HEIGHT_ABOVE_PLAYER: f32 = 2.0;
const RESTORED_PLAYER_HEIGHT: f32 = 100.0;
const SAME_ROAD_LEVEL_MAX_HEIGHT_DIFFERENCE: f32 = 7.0;
// How strongly the fit gives equal progress to players next to each other on neighboring roads
const SIDE_BY_SIDE_FIT_WEIGHT: f64 = 0.01;
const MIN_PROGRESS_PER_METER: f32 = 0.2;
const MIN_FIT_PIECE_LEN: f32 = 0.5;
const MIN_TIGHTNESS: f32 = 0.2;

fn duration_from_seconds(seconds: f32) -> Duration {
    Duration::try_from_secs_f32(seconds).unwrap_or(match seconds > 0.0 {
        true => Duration::MAX,
        false => Duration::ZERO,
    })
}

fn horizontal(vector: Vec3) -> Vec3 {
    Vec3::new(vector.x, 0.0, vector.z)
}

fn forward_from_yaw(yaw_radians: f32) -> Vec3 {
    let (sin_yaw, cos_yaw) = yaw_radians.sin_cos();
    Vec3::new(sin_yaw, 0.0, cos_yaw)
}

fn right_from_forward(forward: Vec3) -> Vec3 {
    forward.cross(Vec3::Y)
}

fn right_from_yaw(yaw_radians: f32) -> Vec3 {
    right_from_forward(forward_from_yaw(yaw_radians))
}

fn horizontal_forward_from_yaw(yaw_radians: f32) -> Vec2 {
    let (sin_yaw, cos_yaw) = yaw_radians.sin_cos();
    Vec2::new(sin_yaw, cos_yaw)
}

fn horizontal_right_from_yaw(yaw_radians: f32) -> Vec2 {
    horizontal_forward_from_yaw(yaw_radians).perp()
}

fn lerp_yaw_radians(from_yaw_radians: f32, to_yaw_radians: f32, fraction: f32) -> f32 {
    normalize_angle(
        from_yaw_radians + normalize_angle(to_yaw_radians - from_yaw_radians) * fraction,
    )
}

// Share of the gap to target that a value smoothed over `smoothing_seconds` closes per step
fn smoothing_fraction_per_step(smoothing_seconds: f32) -> f32 {
    -(-PHYSICS_STEP_SECONDS / smoothing_seconds).exp_m1()
}

fn held_for(since: &mut Option<Duration>, is_holding: bool, sent_at: Duration) -> Duration {
    if !is_holding {
        *since = None;
        return Duration::ZERO;
    }
    sent_at.saturating_sub(*since.get_or_insert(sent_at))
}

fn segments_cross(
    first_start: Vec2,
    first_end: Vec2,
    second_start: Vec2,
    second_end: Vec2,
) -> bool {
    fn side_of_line(origin: Vec2, end: Vec2, point: Vec2) -> f32 {
        (end - origin).perp_dot(point - origin)
    }

    let first_start_side = side_of_line(second_start, second_end, first_start);
    let first_end_side = side_of_line(second_start, second_end, first_end);
    let second_start_side = side_of_line(first_start, first_end, second_start);
    let second_end_side = side_of_line(first_start, first_end, second_end);
    let first_straddles_second = (first_start_side > 0.0) != (first_end_side > 0.0);
    let second_straddles_first = (second_start_side > 0.0) != (second_end_side > 0.0);

    first_straddles_second && second_straddles_first
}

fn box_touches_sphere(
    box_pos: Vec3,
    box_yaw_radians: f32,
    half_extents: Vec3,
    center: Vec3,
    radius: f32,
) -> bool {
    let to_center = center - box_pos;
    let box_forward = forward_from_yaw(box_yaw_radians);
    let box_right = right_from_forward(box_forward);
    let box_offset = Vec3::new(
        to_center.dot(box_right),
        to_center.y,
        to_center.dot(box_forward),
    );
    let offset_outside_box = (box_offset.abs() - half_extents).max(Vec3::ZERO);
    offset_outside_box.length_squared() <= radius * radius
}

#[derive(Debug, PartialEq)]
struct SpeederRaceStartGridSlots {
    player_slots: Vec<usize>,
    npc_slots: Vec<usize>,
}

// Players fill the right column from the back of the start grid, and NPCs fill the columns from the
// front, starting with the left one
fn assign_start_grid_slots(
    start_grid_len: usize,
    player_count: usize,
    columns: usize,
) -> SpeederRaceStartGridSlots {
    let player_slots: Vec<usize> = (0..player_count)
        .map(|player_index| {
            start_grid_len
                .saturating_sub(1)
                .saturating_sub(player_index.saturating_mul(columns))
        })
        .collect();
    let npc_slots = (0..columns)
        .flat_map(|column| (column..start_grid_len).step_by(columns.max(1)))
        .filter(|slot| !player_slots.contains(slot))
        .collect();

    SpeederRaceStartGridSlots {
        player_slots,
        npc_slots,
    }
}

fn places_from_finish_times(finish_seconds: &[f32]) -> Vec<u32> {
    let mut racer_indices_by_place: Vec<usize> = (0..finish_seconds.len()).collect();
    racer_indices_by_place.sort_by(|&racer_index1, &racer_index2| {
        finish_seconds[racer_index1].total_cmp(&finish_seconds[racer_index2])
    });
    places_from_racer_indices(racer_indices_by_place)
}

fn places_from_racer_indices(racer_indices_by_place: Vec<usize>) -> Vec<u32> {
    let mut places = vec![0; racer_indices_by_place.len()];
    for (place, racer_index) in racer_indices_by_place.into_iter().enumerate() {
        places[racer_index] = u32::try_from(place).unwrap_or(u32::MAX);
    }
    places
}

fn add_rider_npc(guid: u64, model_id: u32, pos: Pos) -> AddNpc {
    AddNpc {
        guid,
        name_id: 0,
        model_id,
        unknown3: false,
        chat_text_color: Character::DEFAULT_CHAT_TEXT_COLOR,
        chat_bubble_color: Character::DEFAULT_CHAT_BUBBLE_COLOR,
        chat_scale: 1,
        scale: 1.0,
        pos,
        rot: Pos::default(),
        spawn_animation_id: default_spawn_animation_id(),
        attachments: Vec::new(),
        hostility: Hostility::default(),
        unknown10: 1,
        texture_alias: String::new(),
        tint_name: "".to_string(),
        tint_id: 0,
        unknown11: true,
        offset_y: 0.0,
        composite_effect_id: 0,
        wield_type: WieldType::None,
        name_override: "".to_string(),
        hide_name: true,
        name_offset_x: 0.0,
        name_offset_y: 0.0,
        name_offset_z: 0.0,
        terrain_object_id: 0,
        enable_attachments: false,
        speed: 0.0,
        hide_target_circle: false,
        interactable_size_pct: 100,
        walk_animation_id: -1,
        sprint_animation_id: -1,
        stand_animation_id: -1,
        unknown26: false,
        disable_gravity: true,
        sub_title_id: 0,
        one_shot_animation_id: 0,
        temporary_model: 0,
        effects: vec![],
        disable_interact_popup: true,
        unused_death_animation_id: 0,
        unknown34: false,
        show_health: false,
        enable_camera_clipping: false,
        enable_tilt: false,
        base_attachment_group: BaseAttachmentGroup {
            unknown1: 0,
            unknown2: "".to_string(),
            unknown3: "".to_string(),
            unknown4: 0,
            unknown5: "".to_string(),
        },
        tilt: Pos {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            w: 0.0,
        },
        unknown40: 0,
        bounce_area_id: -1,
        image_set_id: 0,
        clickable: false,
        rider_guid: 0,
        physics: PhysicsState::default(),
        interact_popup_radius: 0.0,
        target: Target::default(),
        variables: vec![],
        rail_id: 0,
        rail_elapsed_seconds: 0.0,
        rail_offset: Pos {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            w: 0.0,
        },
        unknown54: 0,
        rail_unknown1: 0.0,
        rail_unknown2: 0.0,
        auto_interact_radius: 0.0,
        head_customization_override: String::new(),
        hair_customization_override: "".to_string(),
        body_customization_override: "".to_string(),
        override_terrain_model: true,
        hover_glow: 0,
        hover_description: 0,
        fly_over_effect: 0,
        unknown65: 0,
        unknown66: 0,
        unknown67: 0,
        disable_move_to_interact: false,
        unknown69: 0.0,
        unknown70: 0.0,
        unknown71: 0,
        icon_id: Icon::None,
    }
}

// Clients build speeders' orientation from unchecked axes, so normalize server-side
fn normalize_orientation(update: &mut SpeederRaceClientUpdateSpeeder) {
    let speeder_forward = Vec3::from(update.forward)
        .try_normalize()
        .unwrap_or(Vec3::Z);
    let speeder_up = Vec3::from(update.up);
    let speeder_up = speeder_up
        .reject_from_normalized(speeder_forward)
        .try_normalize()
        .unwrap_or_else(|| speeder_forward.any_orthonormal_vector());

    update.forward = Pos3::from(speeder_forward);
    update.up = Pos3::from(speeder_up);
    update.steering = update.steering.clamp(-1.0, 1.0);
}

fn update_is_plausible(
    update: &SpeederRaceClientUpdateSpeeder,
    config: &SpeederRaceStageConfig,
) -> bool {
    let limits = &config.rules.limits;
    let mass = config.speeder.physics.mass;
    let absurd_speed = config.max_speed * limits.absurd_factor;
    let is_within = |value: f32, limit: f32| value.is_finite() && value.abs() <= limit;
    let is_vector_within = |vector: Pos3, limit: f32| {
        is_within(vector.x, limit) && is_within(vector.y, limit) && is_within(vector.z, limit)
    };

    let is_pos_plausible = is_vector_within(update.pos, limits.max_pos);
    let are_axes_plausible = is_vector_within(update.forward, limits.max_axis_component)
        && is_vector_within(update.up, limits.max_axis_component);
    let are_speeds_plausible = is_vector_within(update.speed, absurd_speed)
        && is_vector_within(update.angular_speed, limits.max_angular_speed.to_radians())
        && is_within(
            update.current_speed_cap_kmh,
            absurd_speed * KMH_PER_METERS_PER_SECOND,
        );
    let is_steering_plausible = is_within(update.steering, limits.max_steering);
    let is_boost_timer_plausible = is_within(
        update.boost_timer_seconds,
        config.boost_window_seconds * limits.absurd_factor,
    );
    let are_collisions_plausible = update.collisions.iter().all(|collision| {
        let is_impulse_plausible = is_within(collision.summed_impulse, absurd_speed * mass);
        let is_lifetime_plausible = is_within(
            collision.remaining_lifetime_seconds,
            CONTACT_LIFETIME_SECONDS * limits.absurd_factor,
        );
        let is_closing_speed_plausible = is_within(collision.closing_speed, absurd_speed);
        is_impulse_plausible && is_lifetime_plausible && is_closing_speed_plausible
    });

    is_pos_plausible
        && are_axes_plausible
        && are_speeds_plausible
        && is_steering_plausible
        && is_boost_timer_plausible
        && are_collisions_plausible
}

fn clamp_speed(speed: Pos3, max_speed: f32, max_vertical_speed: f32) -> Pos3 {
    let mut speed = Vec3::from(speed);
    speed.y = speed.y.clamp(-max_vertical_speed, max_vertical_speed);
    Pos3::from(speed.clamp_length_max(max_speed))
}

fn start_grid_world_pos(config: &SpeederRaceStageConfig, start_grid_slot_index: usize) -> Vec3 {
    let offset = config
        .start_grid
        .get(start_grid_slot_index)
        .copied()
        .unwrap_or_default();
    let start_grid_forward =
        Vec3::new(config.start_rot.x, 0.0, config.start_rot.z).normalize_or_zero();
    Vec3::from(config.start_pos)
        + right_from_forward(start_grid_forward) * offset.x
        + Vec3::Y * offset.y
        - start_grid_forward * offset.z
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceRacingGraphPoint {
    id: u32,
    x: f32,
    y: f32,
    z: f32,
    yaw: Angle,
    width: f32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeederRaceRacingGraphData {
    points: Vec<SpeederRaceRacingGraphPoint>,
    edges: Vec<[u32; 2]>,
    start_grid: u32,
    loop_start: u32,
}

impl SpeederRaceRacingGraphData {
    pub fn validate(&self, name: &str) -> Result<(), ConfigError> {
        let mut ids: Vec<u32> = self.points.iter().map(|point| point.id).collect();
        ids.sort_unstable();
        if let Some(duplicate_id) = ids
            .windows(2)
            .find(|neighbor_ids| neighbor_ids[0] == neighbor_ids[1])
            .map(|neighbor_ids| neighbor_ids[0])
        {
            return Err(ConfigError::ConstraintViolated(format!(
                "Racing graph {name} has more than one point with id {duplicate_id}"
            )));
        }

        if let Some(point) = self
            .points
            .iter()
            .find(|point| !point.width.is_finite() || point.width < 0.0)
        {
            return Err(ConfigError::ConstraintViolated(format!(
                "Racing graph {name} point {} has width {}, which is not >= 0",
                point.id, point.width
            )));
        }

        if let Some(point) = self.points.iter().find(|point| {
            ![point.x, point.y, point.z, point.yaw.to_radians()]
                .iter()
                .all(|value| value.is_finite())
        }) {
            return Err(ConfigError::ConstraintViolated(format!(
                "Racing graph {name} point {} has a position or yaw that is not finite",
                point.id
            )));
        }

        let is_known = |id: &u32| ids.binary_search(id).is_ok();
        let referenced_ids = self
            .edges
            .iter()
            .flatten()
            .chain([&self.start_grid, &self.loop_start]);
        if let Some(id) = referenced_ids.into_iter().find(|id| !is_known(id)) {
            return Err(ConfigError::ConstraintViolated(format!(
                "Racing graph {name} names point {id}, which does not exist"
            )));
        }

        Ok(())
    }
}

pub fn load_racing_graphs(
    config_dir: &Path,
) -> Result<HashMap<String, Arc<SpeederRaceRacingGraphData>>, ConfigError> {
    let graphs: HashMap<String, SpeederRaceRacingGraphData> =
        merge_config_dir(&config_dir.join("racing_graphs"))?;
    graphs
        .iter()
        .try_for_each(|(name, graph)| graph.validate(name))?;
    Ok(graphs
        .into_iter()
        .map(|(name, graph)| (name, Arc::new(graph)))
        .collect())
}

fn default_loading_wait_millis() -> u32 {
    90_000
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceGate {
    #[serde(deserialize_with = "deserialize_ground_pos")]
    start: Vec2,
    #[serde(deserialize_with = "deserialize_ground_pos")]
    end: Vec2,
}

fn deserialize_ground_pos<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec2, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct GroundPos {
        x: f32,
        z: f32,
    }

    GroundPos::deserialize(deserializer).map(|pos| Vec2::new(pos.x, pos.z))
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceBoostPadConfig {
    name: String,
    pos: Pos3,
    #[serde(default)]
    slows_down: bool,
    #[serde(default)]
    up: Option<Pos3>,
}

impl SpeederRaceBoostPadConfig {
    pub fn pad_definition(
        &self,
        rules: &SpeederRaceRulesConfig,
        pad_index: u32,
    ) -> SpeederRaceBoostPadDefinition {
        let (pad_type, group_base) = match self.slows_down {
            true => (rules.slowdown_pad_type, rules.slowdown_pad_group_base),
            false => (rules.boost_pad_type, rules.boost_pad_group_base),
        };
        let pos = Pos {
            x: self.pos.x,
            y: self.pos.y,
            z: self.pos.z,
            w: 1.0,
        };
        let up = self.up.unwrap_or(Pos3 {
            x: 0.0,
            y: 1.0,
            z: 0.0,
        });

        SpeederRaceBoostPadDefinition {
            name: self.name.clone(),
            pad_type,
            pos,
            sphere_actor_pos: pos,
            pad_actor_pos: pos,
            pad_actor_up: Pos {
                x: up.x,
                y: up.y,
                z: up.z,
                w: 0.0,
            },
            radius: rules.pad_radius,
            pad_actor_name: rules.pad_actor_name.clone(),
            enabled: true,
            unused1: 0,
            group_id: group_base.saturating_add(pad_index),
            pad_type_activated: pad_type,
            slows_down: self.slows_down,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceForceTriggerConfig {
    name: String,
    center: Pos3,
    radius: f32,
    mode: SpeederRaceForceTriggerMode,
    magnitude_per_mass: f32,
    direction: Pos3,
    enabled: bool,
}

impl SpeederRaceForceTriggerConfig {
    pub fn push_on_box(
        &self,
        is_enabled: impl FnOnce() -> bool,
        mass: f32,
        pos: Vec3,
        box_yaw_radians: f32,
        half_extents: Vec3,
    ) -> Vec3 {
        let center = Vec3::from(self.center);
        if !box_touches_sphere(pos, box_yaw_radians, half_extents, center, self.radius)
            || !is_enabled()
        {
            return Vec3::ZERO;
        }

        let acceleration = self.magnitude(mass) as f32 / mass;
        let direction = Vec3::from(self.direction);
        match self.mode {
            SpeederRaceForceTriggerMode::ConstantDirection => direction * acceleration,
            SpeederRaceForceTriggerMode::AwayFromCenter => {
                let Some(away_direction) = (pos - center).try_normalize() else {
                    return Vec3::ZERO;
                };
                (away_direction - direction * away_direction.dot(direction)) * acceleration
            }
        }
    }

    pub fn packet(&self, mass: f32) -> SpeederRaceForceTrigger {
        SpeederRaceForceTrigger {
            name: self.name.clone(),
            center: self.center,
            radius: self.radius,
            mode: self.mode,
            magnitude: self.magnitude(mass),
            unused1: 0,
            direction: self.direction,
            enabled: self.enabled,
        }
    }

    fn magnitude(&self, mass: f32) -> i32 {
        (self.magnitude_per_mass * mass).round() as i32
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceScriptTriggerConfig {
    name: String,
    trigger_id: u32,
    center: Pos3,
    radius: f32,
    enabled: bool,
    script_name: String,
}

impl SpeederRaceScriptTriggerConfig {
    pub fn packet(&self) -> SpeederRaceScriptTrigger {
        SpeederRaceScriptTrigger {
            name: self.name.clone(),
            trigger_id: self.trigger_id,
            center: self.center,
            radius: self.radius,
            enabled: self.enabled,
        }
    }

    pub fn contains(&self, pos: Vec3) -> bool {
        pos.distance_squared(Vec3::from(self.center)) <= self.radius * self.radius
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceRoadClosure {
    fire_seconds: f32,
    from: u32,
    to: u32,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceScriptConfig {
    name: String,
    steps: Vec<SpeederRaceScriptStep>,
    #[serde(default)]
    road_closures: Vec<SpeederRaceRoadClosure>,
}

impl SpeederRaceScriptConfig {
    pub fn packet(&self) -> SpeederRaceScript {
        SpeederRaceScript {
            name: self.name.clone(),
            steps: self.steps.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct SpeederRaceScriptRun {
    script_index: usize,
    started_at: Duration,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceScriptActorDefinition {
    name: String,
    spawn_asset: String,
    spawn_pos: Pos3,
    facing_axis: Pos3,
    up_axis: Pos3,
    initially_visible: bool,
    physics_contact_response: bool,
}

impl From<&SpeederRaceScriptActorDefinition> for SpeederRaceScriptActor {
    fn from(config: &SpeederRaceScriptActorDefinition) -> Self {
        Self {
            name: config.name.clone(),
            spawn_asset: config.spawn_asset.clone(),
            unused1: Default::default(),
            spawn_pos: config.spawn_pos,
            facing_axis: config.facing_axis,
            up_axis: config.up_axis,
            initially_visible: config.initially_visible,
            physics_contact_response: config.physics_contact_response,
            unused2: Default::default(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct SpeederRacePacketConfig {
    map_id: u32,
    boost_pads: Vec<SpeederRaceBoostPadConfig>,
    script_actors: Vec<SpeederRaceScriptActorDefinition>,
    script_triggers: Vec<SpeederRaceScriptTriggerConfig>,
    script_effects: Vec<SpeederRaceScriptEffect>,
    force_triggers: Vec<SpeederRaceForceTriggerConfig>,
    scripts: Vec<SpeederRaceScriptConfig>,
    countdown_script_name: Option<String>,
    podium_pos: Pos3,
    podium_facing_axis: Pos3,
    flyover_camera_pos: Pos3,
    podium_camera_animation_id: Option<u32>,
    podium_placement_offsets: Vec<Pos3>,
    first_place_sound: Option<String>,
    other_place_sound: Option<String>,
    race_sound: Option<String>,
}

#[derive(Clone, Debug)]
struct SpeederRaceSpeederChoice {
    item_guid: i32,
    config_id: u32,
    actor_file: String,
    texture_alias: String,
    model_key: String,
    collision_file: String,
}

impl SpeederRaceSpeederChoice {
    pub fn apply_to_speeder(&self, speeder: &mut SpeederRaceSpeederConfig) {
        speeder.actor_file = self.actor_file.clone();
        speeder.texture_alias = self.texture_alias.clone();
        speeder.model_key = self.model_key.clone();
        speeder.physics.collision_file = self.collision_file.clone();
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceSpeederModel {
    actor_file: String,
    model_key: String,
    collision_file: String,
    variants: Vec<SpeederRaceSpeederVariant>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceSpeederVariant {
    item_guid: i32,
    config_id: u32,
    texture_alias: String,
}

fn deserialize_speeder_models<'de, D>(
    deserializer: D,
) -> Result<Vec<SpeederRaceSpeederChoice>, D::Error>
where
    D: Deserializer<'de>,
{
    let models: Vec<SpeederRaceSpeederModel> = Deserialize::deserialize(deserializer)?;
    Ok(models
        .into_iter()
        .flat_map(|model| {
            model
                .variants
                .into_iter()
                .map(move |variant| SpeederRaceSpeederChoice {
                    item_guid: variant.item_guid,
                    config_id: variant.config_id,
                    actor_file: model.actor_file.clone(),
                    texture_alias: variant.texture_alias,
                    model_key: model.model_key.clone(),
                    collision_file: model.collision_file.clone(),
                })
        })
        .collect())
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceNpcConfig {
    name_id: i32,
    pace: f32,
    speeder_item_guid: i32,
    #[serde(default)]
    rider_model_id: Option<u32>,
    #[serde(default)]
    forks: Vec<SpeederRaceNpcFork>,
    #[serde(default)]
    fork_group: Option<u32>,
}

impl SpeederRaceNpcConfig {
    pub fn label(&self) -> String {
        format!("NPC {}", self.name_id)
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceNpcFork {
    from: u32,
    to: u32,
    #[serde(default = "default_fork_weight")]
    weight: u32,
    #[serde(default)]
    laps: Option<Vec<u32>>,
    // How much longer this road takes than the others, which the NPC then makes up
    #[serde(default)]
    detour_millis: u32,
}

fn default_fork_weight() -> u32 {
    1
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceNpcDriverConfig {
    rider_model_id: u32,
    rest_height: f32,
    standing_rest_height: f32,
    #[serde(skip)]
    braking: f32,
    #[serde(skip)]
    gear_accelerations: Vec<(f32, f32)>,
    #[serde(skip)]
    throttle_ramp_rate: f32,
    max_lateral_acceleration: f32,
    max_speed: f32,
    max_angular_speed: Angle,
    ground_probe_up: f32,
    ground_probe_depth: f32,
    route: SpeederRaceRouteConfig,
    #[serde(skip)]
    full_steer_angular_speed: f32,
    #[serde(default)]
    pad_seek_millis: Option<u32>,
    #[serde(default)]
    detour_make_up_speed: f32,
    speed_epsilon: f32,
    airborne_clearance: f32,
    height_smoothing_millis: u32,
    #[serde(skip)]
    height_smoothing_fraction_per_step: f32,
    follow_slope: f32,
    finish_deceleration: f32,
    pitch_smoothing_millis: u32,
    #[serde(skip)]
    pitch_smoothing_fraction_per_step: f32,
    min_clearance_fraction: f32,
    lane_change_speed: f32,
    lane_acceleration: f32,
    max_lane_slope: f32,
    climb_slope: f32,
    min_climb_speed: f32,
    full_rest_height_speed: f32,
    pad_min_ahead: f32,
    pad_margin: f32,
    pad_max_lane_shift: f32,
    max_inside_fraction: f32,
    lane_blend_distance: f32,
    lookahead_millis: u32,
    min_lookahead: f32,
    free_body_min_travel_speed: f32,
    free_body_max_lead: Angle,
    free_body_key_press_angle: Angle,
    free_body_exit_offset: f32,
    free_body_exit_yaw: Angle,
    free_body_exit_slip: f32,
    free_body_exit_angular_speed: Angle,
    free_body_reset_drop: f32,
    free_body_road_max_height_difference: f32,
    free_body_search_behind: f32,
    free_body_search_ahead: f32,
    pad_max_height_difference: f32,
    wall_max_normal_y: f32,
    speed_limit_look_millis: u32,
    speed_limit_min_look_ahead: f32,
    follow_distance: f32,
    follow_lateral_range: f32,
    follow_gap: f32,
    follow_gap_gain: f32,
    follow_pace_tolerance: f32,
    follow_release_distance: f32,
    follow_min_speed: f32,
    ride_alongside_range: f32,
    ride_alongside_release_range: f32,
    ride_alongside_overspeed: f32,
    ride_alongside_margin: f32,
    ride_alongside_lead: f32,
    avoid_along_margin: f32,
    avoid_side_margin: f32,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceHitConfig {
    hull_width: f32,
    hull_len: f32,
    hull_height: f32,
    #[serde(default)]
    hull_center_offset: f32,
    max_hit_gap: f32,
    rider_reset_millis: u32,
    rider_reset_speed_change: f32,
}

impl SpeederRaceHitConfig {
    pub fn yaw_inertia(&self, mass: f32) -> f32 {
        self.box_inertia(mass, self.hull_len)
    }

    pub fn roll_inertia(&self, mass: f32) -> f32 {
        self.box_inertia(mass, self.hull_height)
    }

    fn box_inertia(&self, mass: f32, other_side: f32) -> f32 {
        let margin = 2.0 * INERTIA_MARGIN_COUNT * HULL_MARGIN;
        let width = self.hull_width + margin;
        let other_side = other_side + margin;
        mass / 12.0 * (width * width + other_side * other_side)
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceRouteConfig {
    edge_curve_step: f32,
    edge_min_curve_steps: usize,
    edge_max_curve_steps: usize,
    edge_sample_spacing: f32,
    curvature_smoothing_passes: usize,
    curvature_smoothing_side_weight: f32,
    max_edges: usize,
    ahead: f32,
    behind: f32,
    speed_limit_step: f32,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceWrongWayConfig {
    min_speed: f32,
    set_millis: u32,
}

// Each player's client applies boosts itself, so the server only accepts a speed above the top
// speed shortly after the player touches a boost pad
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceBoostCheckConfig {
    speed_tolerance: f32,
    #[serde(default)]
    window_slack_millis: u32,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceLimitsConfig {
    speed_margin: f32,
    teleport_slack: f32,
    absurd_factor: f32,
    max_pos: f32,
    max_angular_speed: Angle,
    // Each player's client sends its updates in bundles, so over less time than this the arrival
    // noise is the measured speed. Samples beyond the cap are dropped, oldest first
    measure_window_millis: u32,
    max_measure_samples: usize,
    max_axis_component: f32,
    max_steering: f32,
    max_contact_records: usize,
}

impl Default for SpeederRaceLimitsConfig {
    fn default() -> Self {
        SpeederRaceLimitsConfig {
            speed_margin: 1.5,
            teleport_slack: 10.0,
            absurd_factor: 10.0,
            max_pos: 100_000.0,
            max_angular_speed: Angle::Radians(100.0),
            measure_window_millis: 50,
            max_measure_samples: 64,
            max_axis_component: 2.0,
            max_steering: 2.0,
            max_contact_records: 4096,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceResetConfig {
    stuck_millis: u32,
    stuck_speed: f32,
    fall_millis: u32,
    fall_depth: f32,
    flipped_millis: u32,
    #[serde(default)]
    cooldown_millis: u32,
    back_distance: f32,
    check_interval_millis: u32,
    #[serde(default)]
    grace_millis: u32,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceRulesConfig {
    score_time_ceiling_millis: u32,
    #[serde(default)]
    dnf_score: i32,
    winning_places: u32,
    #[serde(default)]
    boost_check: Option<SpeederRaceBoostCheckConfig>,
    #[serde(default)]
    limits: SpeederRaceLimitsConfig,
    #[serde(default)]
    reset: Option<SpeederRaceResetConfig>,
    #[serde(default)]
    place_credits: Vec<u32>,
    npc_catch_up_factor: u32,
    #[serde(default = "default_loading_wait_millis")]
    loading_wait_millis: u32,
    max_players: usize,
    start_grid_columns: usize,
    boost_pad_type: u32,
    slowdown_pad_type: u32,
    boost_pad_group_base: u32,
    slowdown_pad_group_base: u32,
    max_chain_step: u32,
    pad_actor_name: String,
    pad_radius: f32,
    rider_reset_animation_id: i32,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceGearConfig {
    shift_mph: f32,
    drive_acceleration: f32,
    brake_deceleration: f32,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceBoostPresetConfig {
    pad_type: u32,
    chain_step: u32,
    #[serde(default)]
    last_chain_step: Option<u32>,
    duration_seconds: f32,
    acceleration: f32,
    #[serde(default)]
    speed_cap_mph: Option<f32>,
    transition_seconds: f32,
    #[serde(default)]
    super_boost: bool,
    #[serde(default)]
    override_speed_cap: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceBoostCapsConfig {
    mph: f32,
    #[serde(default)]
    step_bonus_mph: f32,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceDriveConfig {
    top_speed_mph: f32,
    speedometer_plain_cap_fill: f32,
    #[serde(default)]
    hard_hit_shake: f32,
    boost_caps: SpeederRaceBoostCapsConfig,
    vertical_speed_cap_mph: f32,
    brake_impulse_friction_fraction: f32,
    steer_push_full_per_mass: f32,
    #[serde(default)]
    steer_push_zero_per_mass: Option<f32>,
    #[serde(default)]
    boost_steer_push_full_per_mass: Option<f32>,
    #[serde(default)]
    boost_steer_push_zero_per_mass: Option<f32>,
    #[serde(default)]
    boost_center_side_friction: Option<f32>,
    #[serde(default)]
    boost_center_side_friction_sliding: Option<f32>,
    #[serde(default)]
    boost_center_forward_friction: Option<f32>,
    #[serde(default)]
    boost_center_forward_friction_sliding: Option<f32>,
    #[serde(default)]
    boost_steering_ramp_rate: Option<f32>,
    #[serde(default)]
    boost_yaw_rate_grounded: Option<Angle>,
    #[serde(default)]
    boost_yaw_rate_airborne: Option<Angle>,
    #[serde(default)]
    speeder_bump_coefficient_per_mass: f32,
    #[serde(default)]
    speeder_bump_min_per_mass: f32,
    #[serde(default)]
    contact_push_gain_per_mass: f32,
    impact_tier_soft_per_mass: f32,
    impact_tier_side_per_mass: f32,
    impact_tier_hard_per_mass: f32,
    gears: Vec<SpeederRaceGearConfig>,
    boost_presets: Vec<SpeederRaceBoostPresetConfig>,
}

impl SpeederRaceDriveConfig {
    pub fn fill_derived_values(
        &self,
        speeder: &mut SpeederRaceSpeederConfig,
        audio: &SpeederRaceAudioDefinition,
        hits: &SpeederRaceHitConfig,
        npc_driver: &mut SpeederRaceNpcDriverConfig,
    ) {
        self.fill_derived_physics(&mut speeder.physics);

        let top_speed_kmh = speeder.physics.top_speed_kmh;
        speeder.audio.low_pitch_speed_kmh = audio.low_pitch_top_speed_share * top_speed_kmh;
        speeder.audio.normal_pitch_speed_kmh = audio.normal_pitch_top_speed_share * top_speed_kmh;
        speeder.audio.high_pitch_speed_kmh = audio.high_pitch_top_speed_share * top_speed_kmh;

        npc_driver.full_steer_angular_speed = speeder.physics.yaw_rate_grounded;
        npc_driver.height_smoothing_fraction_per_step = smoothing_fraction_per_step(
            Duration::from_millis(npc_driver.height_smoothing_millis.into()).as_secs_f32(),
        );
        npc_driver.pitch_smoothing_fraction_per_step = smoothing_fraction_per_step(
            Duration::from_millis(npc_driver.pitch_smoothing_millis.into()).as_secs_f32(),
        );

        let mass = speeder.physics.mass;
        speeder.tail.impact_tier_soft = self.impact_tier_soft_per_mass * mass;
        speeder.tail.impact_tier_side = self.impact_tier_side_per_mass * mass;
        speeder.tail.impact_tier_hard = self.impact_tier_hard_per_mass * mass;

        speeder.physics.trigger_box_quarter_size = Pos3 {
            x: hits.hull_width / 2.0,
            y: hits.hull_height / 2.0,
            z: hits.hull_len / 2.0,
        };

        let camera = &mut speeder.camera;
        camera.impact_shake_threshold = speeder.tail.impact_tier_soft;
        camera.impact_shake_scale =
            self.hard_hit_shake / (speeder.tail.impact_tier_hard - camera.impact_shake_threshold);

        if let Some(gear) = self.gears.first() {
            npc_driver.braking = gear.brake_deceleration;
        }
        npc_driver.gear_accelerations = self
            .gears
            .iter()
            .map(|gear| {
                (
                    gear.shift_mph * KMH_PER_MPH / KMH_PER_METERS_PER_SECOND,
                    gear.drive_acceleration,
                )
            })
            .collect();
        npc_driver.throttle_ramp_rate = speeder.physics.throttle_ramp_rate;
    }

    fn fill_derived_physics(&self, physics: &mut SpeederRacePhysicsConfig) {
        let mass = physics.mass;
        physics.top_speed_kmh = self.top_speed_mph * KMH_PER_MPH;
        physics.vertical_speed_cap_kmh = self.vertical_speed_cap_mph * KMH_PER_MPH;
        physics.extra_yaw_upper_speed_kmh = physics.top_speed_kmh;
        physics.speedometer_max_kmh =
            physics.top_speed_kmh / (self.speedometer_plain_cap_fill * SPEEDOMETER_ARC_FRACTION);
        physics.brake_impulse_cap = self.brake_impulse_friction_fraction
            * physics.center_forward_friction
            * mass
            * physics.gravity
            * PHYSICS_STEP_SECONDS;

        let steer_push_full = self.steer_push_full_per_mass;
        let boost_steer_push_full = self
            .boost_steer_push_full_per_mass
            .unwrap_or(steer_push_full);
        physics.steer_push_full = steer_push_full * mass;
        physics.steer_push_zero = self.steer_push_zero_per_mass.unwrap_or(steer_push_full) * mass;
        physics.boost_steer_push_full = boost_steer_push_full * mass;
        physics.boost_steer_push_zero = self
            .boost_steer_push_zero_per_mass
            .unwrap_or(boost_steer_push_full)
            * mass;

        physics.speeder_bump_coefficient = self.speeder_bump_coefficient_per_mass * mass;
        // Client uses the flagged values against racers whose GUID has the low nibble it labels
        // as an NPC's. Players' GUIDs can have that nibble too, so the values are the same
        physics.speeder_bump_coefficient_flagged = physics.speeder_bump_coefficient;
        physics.speeder_bump_min = self.speeder_bump_min_per_mass * mass;
        physics.speeder_bump_min_flagged = physics.speeder_bump_min;

        physics.boost_center_side_friction = self
            .boost_center_side_friction
            .unwrap_or(physics.center_side_friction);
        physics.boost_center_side_friction_sliding = self
            .boost_center_side_friction_sliding
            .unwrap_or(physics.center_side_friction_sliding);
        physics.boost_center_forward_friction = self
            .boost_center_forward_friction
            .unwrap_or(physics.center_forward_friction);
        physics.boost_center_forward_friction_sliding = self
            .boost_center_forward_friction_sliding
            .unwrap_or(physics.center_forward_friction_sliding);
        physics.boost_steering_ramp_rate = self
            .boost_steering_ramp_rate
            .unwrap_or(physics.steering_ramp_rate);
        physics.boost_yaw_rate_grounded = self
            .boost_yaw_rate_grounded
            .map_or(physics.yaw_rate_grounded, Angle::to_radians);
        physics.boost_yaw_rate_airborne = self
            .boost_yaw_rate_airborne
            .map_or(physics.yaw_rate_airborne, Angle::to_radians);

        physics.center_rest_len =
            physics.corner_rest_len + physics.front_wheel_radius - CENTER_WHEEL_RADIUS;
        physics.contact_push_gain = self.contact_push_gain_per_mass * mass;

        physics.gear_table = self
            .gears
            .iter()
            .map(|gear| Pos3 {
                x: gear.shift_mph * KMH_PER_MPH,
                y: gear.drive_acceleration * mass,
                z: gear.brake_deceleration * mass,
            })
            .collect();

        physics.boost_presets = self
            .boost_presets
            .iter()
            .flat_map(|preset| {
                let last_chain_step = preset.last_chain_step.unwrap_or(preset.chain_step);
                (preset.chain_step..=last_chain_step).map(move |chain_step| (preset, chain_step))
            })
            .map(|(preset, chain_step)| {
                let extra_steps = chain_step.saturating_sub(1) as f32;
                let speed_cap_kmh = preset
                    .speed_cap_mph
                    .unwrap_or(self.boost_caps.mph + extra_steps * self.boost_caps.step_bonus_mph)
                    * KMH_PER_MPH;

                SpeederRaceBoostPreset {
                    pad_type: preset.pad_type,
                    group_activated: false,
                    assist_tier: ASSIST_TIER,
                    chain_step,
                    duration_center_seconds: preset.duration_seconds,
                    duration_edge_seconds: preset.duration_seconds,
                    force_center: preset.acceleration * mass,
                    force_edge: preset.acceleration * mass,
                    speed_cap_center_kmh: speed_cap_kmh,
                    speed_cap_edge_kmh: speed_cap_kmh,
                    transition_center_seconds: preset.transition_seconds,
                    transition_edge_seconds: preset.transition_seconds,
                    unused1: 0.0,
                    unused2: 0.0,
                    super_boost: preset.super_boost,
                    override_speed_cap: preset.override_speed_cap,
                }
            })
            .collect();
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRacePhysicsDefinition {
    collision_file: String,
    mass: f32,
    center_of_mass: Pos3,
    steering_scale: f32,
    suspension_anchors: Vec<Pos3>,
    suspension_stiffness: f32,
    suspension_relaxation_damping: f32,
    suspension_compression_damping: f32,
    corner_rest_len: f32,
    wheel_travel_cm: f32,
    front_wheel_radius: f32,
    rear_wheel_radius: f32,
    yaw_rate_grounded: Angle,
    yaw_rate_airborne: Angle,
    extra_yaw_gain: f32,
    extra_yaw_lower_speed_kmh: f32,
    gravity: f32,
    airborne_righting_strength: f32,
    #[serde(default)]
    boost_key_force: f32,
    #[serde(default)]
    boost_key_refill_rate: f32,
    #[serde(default)]
    boost_key_drain_rate: f32,
    throttle_ramp_rate: f32,
    brake_ramp_rate: f32,
    steering_ramp_rate: f32,
    center_forward_friction: f32,
    center_forward_friction_sliding: f32,
    center_side_friction: f32,
    center_side_friction_sliding: f32,
    airborne_boost_gravity_throttle: f32,
    airborne_boost_gravity_brake: f32,
    ccd_motion_threshold: f32,
    ccd_sphere_radius: f32,
    #[serde(default)]
    boost_key_slipstream_refill_rate: f32,
    #[serde(default)]
    boost_key_slipstream_min_speed_kmh: f32,
    #[serde(default)]
    boost_key_slipstream_min_cos_angle: f32,
    #[serde(default)]
    boost_key_slipstream_max_distance: f32,
    #[serde(default)]
    contact_spin_gain: f32,
    speeder_bump_direction_away: bool,
}

impl From<&SpeederRacePhysicsDefinition> for SpeederRacePhysicsConfig {
    fn from(config: &SpeederRacePhysicsDefinition) -> Self {
        Self {
            collision_file: config.collision_file.clone(),
            mass: config.mass,
            center_of_mass: config.center_of_mass,
            trigger_box_quarter_size: Default::default(),
            unused1: Default::default(),
            unused2: Default::default(),
            brake_impulse_cap: Default::default(),
            steering_scale: config.steering_scale,
            suspension_anchors: config.suspension_anchors.clone(),
            unused3: Default::default(),
            suspension_stiffness: config.suspension_stiffness,
            suspension_relaxation_damping: config.suspension_relaxation_damping,
            suspension_compression_damping: config.suspension_compression_damping,
            corner_rest_len: config.corner_rest_len,
            center_rest_len: Default::default(),
            wheel_travel_cm: config.wheel_travel_cm,
            front_wheel_radius: config.front_wheel_radius,
            rear_wheel_radius: config.rear_wheel_radius,
            unused4: Default::default(),
            top_speed_kmh: Default::default(),
            speedometer_max_kmh: Default::default(),
            vertical_speed_cap_kmh: Default::default(),
            yaw_rate_grounded: config.yaw_rate_grounded.to_radians(),
            yaw_rate_airborne: config.yaw_rate_airborne.to_radians(),
            extra_yaw_gain: config.extra_yaw_gain,
            extra_yaw_upper_speed_kmh: Default::default(),
            extra_yaw_lower_speed_kmh: config.extra_yaw_lower_speed_kmh,
            gravity: config.gravity,
            airborne_righting_strength: config.airborne_righting_strength,
            unused5: Default::default(),
            boost_key_force: config.boost_key_force,
            unused6: Default::default(),
            unused7: Default::default(),
            boost_key_refill_rate: config.boost_key_refill_rate,
            boost_key_drain_rate: config.boost_key_drain_rate,
            throttle_ramp_rate: config.throttle_ramp_rate,
            brake_ramp_rate: config.brake_ramp_rate,
            steering_ramp_rate: config.steering_ramp_rate,
            gear_table: Default::default(),
            center_forward_friction: config.center_forward_friction,
            center_forward_friction_sliding: config.center_forward_friction_sliding,
            center_side_friction: config.center_side_friction,
            center_side_friction_sliding: config.center_side_friction_sliding,
            airborne_boost_gravity_throttle: config.airborne_boost_gravity_throttle,
            airborne_boost_gravity_brake: config.airborne_boost_gravity_brake,
            steer_push_zero: Default::default(),
            steer_push_full: Default::default(),
            ccd_motion_threshold: config.ccd_motion_threshold,
            ccd_sphere_radius: config.ccd_sphere_radius,
            boost_key_slipstream_refill_rate: config.boost_key_slipstream_refill_rate,
            boost_key_slipstream_min_speed_kmh: config.boost_key_slipstream_min_speed_kmh,
            boost_key_slipstream_min_cos_angle: config.boost_key_slipstream_min_cos_angle,
            boost_key_slipstream_max_distance: config.boost_key_slipstream_max_distance,
            boost_presets: Default::default(),
            contact_push_gain: Default::default(),
            speeder_bump_coefficient: Default::default(),
            speeder_bump_coefficient_flagged: Default::default(),
            speeder_bump_min: Default::default(),
            speeder_bump_min_flagged: Default::default(),
            contact_spin_gain: config.contact_spin_gain,
            speeder_bump_direction_away: config.speeder_bump_direction_away,
            unused8: Default::default(),
            unused9: Default::default(),
            unused10: Default::default(),
            unused11: Default::default(),
            boost_steer_push_full: Default::default(),
            boost_steer_push_zero: Default::default(),
            boost_center_side_friction: Default::default(),
            boost_center_side_friction_sliding: Default::default(),
            boost_center_forward_friction: Default::default(),
            boost_center_forward_friction_sliding: Default::default(),
            boost_steering_ramp_rate: Default::default(),
            boost_yaw_rate_grounded: Default::default(),
            boost_yaw_rate_airborne: Default::default(),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceCameraDefinition {
    #[serde(default)]
    debug_draw_flag_sets: f32,
    #[serde(default)]
    debug_draw_flag_rays: f32,
    collision_radius: f32,
    min_distance: f32,
    push_out_rate: f32,
    lean_yaw_scale: f32,
    lean_yaw_rate: f32,
    speed_smoothing_rate: f32,
    speed_low: f32,
    speed_mid: f32,
    speed_high: f32,
    look_ahead_low: f32,
    look_ahead_mid: f32,
    look_ahead_high: f32,
    distance_behind_low: f32,
    distance_behind_mid: f32,
    distance_behind_high: f32,
    eye_height_low: f32,
    eye_height_mid: f32,
    eye_height_high: f32,
    distance_rate_high: f32,
    distance_rate_boost: f32,
    distance_rate_low: f32,
    distance_rate_mid: f32,
    swing_rate_high: f32,
    swing_rate_low: f32,
    swing_rate_mid: f32,
    swing_rate_airborne: f32,
    eye_rise_rate_high: f32,
    eye_rise_rate_low: f32,
    eye_rise_rate_mid: f32,
    eye_lower_rate_high: f32,
    eye_lower_rate_low: f32,
    eye_lower_rate_mid: f32,
    look_blend_airborne: f32,
    look_recover_grounded: f32,
    look_fall_airborne_per_frame: f32,
    upright_penalty_weight: f32,
    reverse_scale_target: f32,
    reverse_scale_rate: f32,
    reverse_scale_return_rate: f32,
    boost_shake: f32,
    super_boost_shake: f32,
    eye_shake_fraction: f32,
    shake_decay: f32,
    roll_penalty: f32,
    impact_decay_rate: f32,
    wall_slide_fraction: f32,
    pitch_follow: f32,
    look_smoothing_samples: u32,
    fov: Angle,
    fov_boost_default: Angle,
    fov_boost_default_rate: f32,
    fov_rate: f32,
    fov_super_boost: Angle,
    fov_super_boost_rate: f32,
    fov_slowdown_pad: Angle,
    fov_slowdown_pad_rate: f32,
}

impl From<&SpeederRaceCameraDefinition> for SpeederRaceCameraConfig {
    fn from(config: &SpeederRaceCameraDefinition) -> Self {
        Self {
            debug_draw_flag_sets: config.debug_draw_flag_sets,
            debug_draw_flag_rays: config.debug_draw_flag_rays,
            collision_radius: config.collision_radius,
            min_distance: config.min_distance,
            push_out_rate: config.push_out_rate,
            lean_yaw_scale: config.lean_yaw_scale,
            lean_yaw_rate: config.lean_yaw_rate,
            speed_smoothing_rate: config.speed_smoothing_rate,
            speed_low: config.speed_low,
            speed_mid: config.speed_mid,
            speed_high: config.speed_high,
            look_ahead_low: config.look_ahead_low,
            look_ahead_mid: config.look_ahead_mid,
            look_ahead_high: config.look_ahead_high,
            distance_behind_low: config.distance_behind_low,
            distance_behind_mid: config.distance_behind_mid,
            distance_behind_high: config.distance_behind_high,
            eye_height_low: config.eye_height_low,
            eye_height_mid: config.eye_height_mid,
            eye_height_high: config.eye_height_high,
            distance_rate_high: config.distance_rate_high,
            distance_rate_boost: config.distance_rate_boost,
            distance_rate_low: config.distance_rate_low,
            distance_rate_mid: config.distance_rate_mid,
            swing_rate_high: config.swing_rate_high,
            swing_rate_low: config.swing_rate_low,
            swing_rate_mid: config.swing_rate_mid,
            swing_rate_airborne: config.swing_rate_airborne,
            eye_rise_rate_high: config.eye_rise_rate_high,
            eye_rise_rate_low: config.eye_rise_rate_low,
            eye_rise_rate_mid: config.eye_rise_rate_mid,
            eye_lower_rate_high: config.eye_lower_rate_high,
            eye_lower_rate_low: config.eye_lower_rate_low,
            eye_lower_rate_mid: config.eye_lower_rate_mid,
            look_blend_airborne: config.look_blend_airborne,
            look_recover_grounded: config.look_recover_grounded,
            look_fall_airborne_per_frame: config.look_fall_airborne_per_frame,
            upright_penalty_weight: config.upright_penalty_weight,
            reverse_scale_target: config.reverse_scale_target,
            reverse_scale_rate: config.reverse_scale_rate,
            reverse_scale_return_rate: config.reverse_scale_return_rate,
            boost_shake: config.boost_shake,
            super_boost_shake: config.super_boost_shake,
            eye_shake_fraction: config.eye_shake_fraction,
            shake_decay: config.shake_decay,
            roll_penalty: config.roll_penalty,
            impact_shake_threshold: Default::default(),
            impact_shake_scale: Default::default(),
            impact_decay_rate: config.impact_decay_rate,
            wall_slide_fraction: config.wall_slide_fraction,
            pitch_follow: config.pitch_follow,
            look_smoothing_samples: config.look_smoothing_samples,
            fov: config.fov.to_degrees(),
            fov_boost_default: config.fov_boost_default.to_degrees(),
            fov_boost_default_rate: config.fov_boost_default_rate,
            fov_rate: config.fov_rate,
            fov_activated_pad_boost: config.fov_boost_default.to_degrees(),
            fov_activated_pad_boost_rate: config.fov_boost_default_rate,
            fov_super_boost: config.fov_super_boost.to_degrees(),
            fov_super_boost_rate: config.fov_super_boost_rate,
            fov_slowdown_pad: config.fov_slowdown_pad.to_degrees(),
            fov_slowdown_pad_rate: config.fov_slowdown_pad_rate,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceAudioDefinition {
    engine_loop: String,
    boost_on_1: String,
    boost_on_2: String,
    boost_on_3: String,
    boost_on_4: String,
    boost_off_1: String,
    boost_off_2: String,
    boost_off_3: String,
    boost_off_4: String,
    low_pitch_top_speed_share: f32,
    normal_pitch_top_speed_share: f32,
    high_pitch_top_speed_share: f32,
    low_pitch_below_normal: f32,
    high_pitch_above_normal: f32,
    pitch_wobble_amplitude: f32,
    pitch_wobble_min_period_millis: f32,
    pitch_wobble_max_period_millis: f32,
}

impl From<&SpeederRaceAudioDefinition> for SpeederRaceAudioConfig {
    fn from(config: &SpeederRaceAudioDefinition) -> Self {
        Self {
            engine_loop: config.engine_loop.clone(),
            boost_on_1: config.boost_on_1.clone(),
            boost_on_2: config.boost_on_2.clone(),
            boost_on_3: config.boost_on_3.clone(),
            boost_on_4: config.boost_on_4.clone(),
            boost_off_1: config.boost_off_1.clone(),
            boost_off_2: config.boost_off_2.clone(),
            boost_off_3: config.boost_off_3.clone(),
            boost_off_4: config.boost_off_4.clone(),
            low_pitch_speed_kmh: Default::default(),
            normal_pitch_speed_kmh: Default::default(),
            high_pitch_speed_kmh: Default::default(),
            low_pitch_below_normal: config.low_pitch_below_normal,
            high_pitch_above_normal: config.high_pitch_above_normal,
            pitch_wobble_amplitude: config.pitch_wobble_amplitude,
            unused1: Default::default(),
            pitch_wobble_min_period_millis: config.pitch_wobble_min_period_millis,
            pitch_wobble_max_period_millis: config.pitch_wobble_max_period_millis,
            unused2: Default::default(),
            unused3: Default::default(),
            unused4: Default::default(),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceBoostActivationEffect {
    chain_step: u32,
    effect_id: u32,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceTailDefinition {
    visual_smoothing_rate: f32,
    hover_smoothing_rate: f32,
    driving_effect: i32,
    #[serde(default)]
    wheel_contact_effect: Option<u32>,
    boost_activation_effects: Vec<SpeederRaceBoostActivationEffect>,
    ground_effect_fast_default: i32,
    ground_effect_fast_snow: i32,
    ground_effect_fast_energy: i32,
    ground_effect_fast_industrial: i32,
    #[serde(default)]
    ground_effect_slow_default: Option<u32>,
    #[serde(default)]
    ground_effect_slow_snow: Option<u32>,
    #[serde(default)]
    ground_effect_slow_energy: Option<u32>,
    #[serde(default)]
    ground_effect_slow_industrial: Option<u32>,
    collision_effect_default: i32,
    collision_effect_snow: i32,
    collision_effect_energy: i32,
    collision_effect_industrial: i32,
    boost_activation_slowdown_pad_effect: i32,
}

impl From<&SpeederRaceTailDefinition> for SpeederRaceTailConfig {
    fn from(config: &SpeederRaceTailDefinition) -> Self {
        Self {
            visual_smoothing_rate: config.visual_smoothing_rate,
            hover_smoothing_rate: config.hover_smoothing_rate,
            impact_tier_soft: Default::default(),
            impact_tier_side: Default::default(),
            impact_tier_hard: Default::default(),
            driving_effect: config.driving_effect,
            wheel_contact_effect: SpeederRaceOptionalEffect(config.wheel_contact_effect),
            driving_boost_effect: config.driving_effect,
            wheel_contact_boost_effect: SpeederRaceOptionalEffect(config.wheel_contact_effect),
            // Client picks an effect by chain step, and never plays the one at step 0
            boost_activation_effects: iter::once(0)
                .chain(
                    config
                        .boost_activation_effects
                        .iter()
                        .map(|effect| effect.effect_id),
                )
                .collect(),
            boost_activation_group_activated_effect: SpeederRaceOptionalEffect(
                config
                    .boost_activation_effects
                    .first()
                    .map(|effect| effect.effect_id),
            ),
            ground_effect_fast_default: config.ground_effect_fast_default,
            ground_effect_fast_snow: config.ground_effect_fast_snow,
            ground_effect_fast_energy: config.ground_effect_fast_energy,
            ground_effect_fast_industrial: config.ground_effect_fast_industrial,
            ground_effect_slow_default: SpeederRaceOptionalEffect(
                config.ground_effect_slow_default,
            ),
            ground_effect_slow_snow: SpeederRaceOptionalEffect(config.ground_effect_slow_snow),
            ground_effect_slow_energy: SpeederRaceOptionalEffect(config.ground_effect_slow_energy),
            ground_effect_slow_industrial: SpeederRaceOptionalEffect(
                config.ground_effect_slow_industrial,
            ),
            collision_effect_default: config.collision_effect_default,
            collision_effect_snow: config.collision_effect_snow,
            collision_effect_energy: config.collision_effect_energy,
            collision_effect_industrial: config.collision_effect_industrial,
            unused1: Default::default(),
            boost_activation_slowdown_pad_effect: config.boost_activation_slowdown_pad_effect,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceSpeederDefinition {
    vehicle_type: String,
    texture_alias: String,
    actor_file: String,
    model_key: String,
    physics: SpeederRacePhysicsDefinition,
    camera: SpeederRaceCameraDefinition,
    audio: SpeederRaceAudioDefinition,
    tail: SpeederRaceTailDefinition,
}

impl From<&SpeederRaceSpeederDefinition> for SpeederRaceSpeederConfig {
    fn from(config: &SpeederRaceSpeederDefinition) -> Self {
        Self {
            vehicle_type: config.vehicle_type.clone(),
            unused1: Default::default(),
            texture_alias: config.texture_alias.clone(),
            actor_file: config.actor_file.clone(),
            unused2: Default::default(),
            unused3: Default::default(),
            unused4: Default::default(),
            unused5: Default::default(),
            model_key: config.model_key.clone(),
            physics: (&config.physics).into(),
            camera: (&config.camera).into(),
            audio: (&config.audio).into(),
            tail: (&config.tail).into(),
        }
    }
}

#[derive(Clone, Copy)]
enum SpeederRaceNumberRule {
    Finite,
    NotNegative,
    Positive,
    Seconds,
    Mph,
}

impl SpeederRaceNumberRule {
    pub fn check_optional(self, name: &str, value: Option<f32>) -> Result<(), String> {
        value.map_or(Ok(()), |value| self.check(name, value))
    }

    pub fn check(self, name: &str, value: f32) -> Result<(), String> {
        let is_valid = value.is_finite()
            && match self {
                Self::Finite => true,
                Self::NotNegative => value >= 0.0,
                Self::Positive => value > 0.0,
                Self::Seconds => (0.0..=MAX_CONFIG_SECONDS).contains(&value),
                Self::Mph => (0.0..=MAX_CONFIG_MPH).contains(&value),
            };

        if is_valid {
            return Ok(());
        }

        Err(match self {
            Self::Finite => format!("Config value {name} {value} is not a number"),
            Self::NotNegative => {
                format!("Config value {name} {value} is not a number >= 0")
            }
            Self::Positive => format!("Config value {name} {value} is not > 0"),
            Self::Seconds => {
                format!(
                    "Config value {name} {value} is not between 0 and {MAX_CONFIG_SECONDS} seconds"
                )
            }
            Self::Mph => {
                format!("Config value {name} {value} is not between 0 and {MAX_CONFIG_MPH} mph")
            }
        })
    }
}

#[derive(Clone, Copy)]
struct SpeederRaceAboveZero;

impl SpeederRaceAboveZero {
    pub fn check<T: PartialEq + From<u8>>(self, name: &str, value: T) -> Result<(), String> {
        match value == T::from(0) {
            true => Err(format!("Config value {name} is not > 0")),
            false => Ok(()),
        }
    }
}

macro_rules! check_rule {
    ($rule:expr, $path:literal, $section:expr; optional $($field:ident),+ $(,)?) => {
        $($rule.check_optional(concat!($path, ".", stringify!($field)), $section.$field)?;)+
    };
    ($rule:expr, $path:literal, $section:expr; $($field:ident),+ $(,)?) => {
        $($rule.check(concat!($path, ".", stringify!($field)), $section.$field)?;)+
    };
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeederRaceFlyOver {
    animation_id: u32,
    seconds: f32,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeederRaceStageConfigDefinition {
    lap_count: u32,
    racing_graph_name: String,
    start_pos: Pos3,
    start_rot: Pos3,
    start_grid: Vec<Pos3>,
    gates: Vec<SpeederRaceGate>,
    #[serde(rename = "speeders", deserialize_with = "deserialize_speeder_models")]
    speeder_choices: Vec<SpeederRaceSpeederChoice>,
    npcs: Vec<SpeederRaceNpcConfig>,
    npc_driver: SpeederRaceNpcDriverConfig,
    hits: SpeederRaceHitConfig,
    wrong_way: SpeederRaceWrongWayConfig,
    flyovers: Vec<SpeederRaceFlyOver>,
    #[serde(default)]
    track_bvh_name: Option<String>,
    #[serde(default)]
    lap_gate_actor: Option<String>,
    #[serde(default)]
    lap_gate_pos: Pos3,
    max_race_millis: u32,
    podium_delay_millis: u32,
    speeder: SpeederRaceSpeederDefinition,
    #[serde(default, rename = "config")]
    packet_config: SpeederRacePacketConfig,
    drive: SpeederRaceDriveConfig,
    rules: SpeederRaceRulesConfig,
    #[serde(skip)]
    max_speed: f32,
    #[serde(skip)]
    boost_window_seconds: f32,
    #[serde(skip)]
    cruise_speed: f32,
    #[serde(skip)]
    boost_speed: f32,
}

impl SpeederRaceStageConfigDefinition {
    pub fn highest_ground_speed(speeder: &SpeederRaceSpeederConfig) -> f32 {
        let physics = &speeder.physics;
        let highest_kmh = physics
            .boost_presets
            .iter()
            .flat_map(|preset| [preset.speed_cap_center_kmh, preset.speed_cap_edge_kmh])
            .chain([physics.top_speed_kmh])
            .fold(0.0, f32::max);
        highest_kmh / KMH_PER_METERS_PER_SECOND
    }

    pub fn boost_window_seconds(&self, speeder: &SpeederRaceSpeederConfig) -> f32 {
        let longest_boost_seconds = self
            .drive
            .boost_presets
            .iter()
            .map(|preset| preset.duration_seconds + preset.transition_seconds)
            .fold(0.0, f32::max);
        let top_speed_kmh = speeder.physics.top_speed_kmh;
        let cap_fall_seconds = (Self::highest_ground_speed(speeder) * KMH_PER_METERS_PER_SECOND
            - top_speed_kmh)
            .max(0.0)
            / SPEED_CAP_FALL_KMH_PER_SECOND;
        let slack_seconds = self.rules.boost_check.as_ref().map_or(0.0, |check| {
            Duration::from_millis(check.window_slack_millis.into()).as_secs_f32()
        });

        longest_boost_seconds + cap_fall_seconds + slack_seconds
    }

    pub fn check(&self) -> Result<(), String> {
        if self.drive.gears.is_empty() {
            return Err(
                "Config value drive.gears is empty: the NPCs would not accelerate or brake"
                    .to_string(),
            );
        }

        let countdown_script_name = self.packet_config.countdown_script_name.as_ref();
        let toggling_script = self.packet_config.scripts.iter().find(|script| {
            let is_countdown_script = Some(&script.name) == countdown_script_name;
            let toggles_force_trigger = script
                .steps
                .iter()
                .any(|step| step.step_type == SpeederRaceScriptStepType::SetForceTriggerEnabled);
            !is_countdown_script && toggles_force_trigger
        });
        if let Some(script) = toggling_script {
            return Err(format!(
                "Script {} turns a force trigger on or off but is not the countdown script, so the NPCs do not follow it",
                script.name
            ));
        }

        self.check_scripts()?;
        self.check_numbers()?;
        self.check_relations()
    }

    fn check_scripts(&self) -> Result<(), String> {
        let packet_config = &self.packet_config;
        let mut trigger_ids = HashSet::new();
        for trigger in &packet_config.script_triggers {
            if trigger.trigger_id == 0 || !trigger_ids.insert(trigger.trigger_id) {
                return Err(format!(
                    "Script trigger {} needs a trigger_id that is not 0 or used by another trigger",
                    trigger.name
                ));
            }
            let has_script = packet_config
                .scripts
                .iter()
                .any(|script| script.name == trigger.script_name);
            if !has_script {
                return Err(format!(
                    "Script trigger {} runs unknown script {}",
                    trigger.name, trigger.script_name
                ));
            }
        }

        Ok(())
    }

    fn check_route(&self) -> Result<(), String> {
        use SpeederRaceNumberRule::{NotNegative, Positive};

        let route = &self.npc_driver.route;
        check_rule!(Positive, "npc_driver.route", route; edge_curve_step, edge_sample_spacing, ahead, speed_limit_step);
        check_rule!(NotNegative, "npc_driver.route", route; behind);
        if !(0.0..=0.5).contains(&route.curvature_smoothing_side_weight) {
            return Err(format!(
                "Config value npc_driver.route.curvature_smoothing_side_weight {} is not between 0 and 0.5",
                route.curvature_smoothing_side_weight
            ));
        }

        check_rule!(SpeederRaceAboveZero, "npc_driver.route", route; edge_min_curve_steps, max_edges);
        if route.edge_max_curve_steps < route.edge_min_curve_steps {
            return Err(format!(
                "Config value npc_driver.route.edge_max_curve_steps {} is below edge_min_curve_steps {}",
                route.edge_max_curve_steps, route.edge_min_curve_steps
            ));
        }
        Ok(())
    }

    fn check_numbers(&self) -> Result<(), String> {
        use SpeederRaceNumberRule::{Finite, Mph, NotNegative, Positive, Seconds};

        let (rules, drive, driver) = (&self.rules, &self.drive, &self.npc_driver);
        let (hits, physics) = (&self.hits, &self.speeder.physics);

        check_rule!(Positive, "speeder.physics", physics; mass, gravity, throttle_ramp_rate);
        Positive.check(
            "speeder.physics.yaw_rate_grounded",
            physics.yaw_rate_grounded.to_radians(),
        )?;
        check_rule!(NotNegative, "speeder.physics", physics; center_side_friction, center_side_friction_sliding);
        check_rule!(Positive, "hits", hits; hull_width, hull_len, hull_height);
        check_rule!(Finite, "hits", hits; hull_center_offset);
        check_rule!(NotNegative, "hits", hits; max_hit_gap, rider_reset_speed_change);
        check_rule!(Finite, "wrong_way", self.wrong_way; min_speed);

        check_rule!(Positive, "rules", rules; pad_radius);
        check_rule!(Positive, "rules.limits", rules.limits; max_axis_component, max_steering);
        check_rule!(Positive, "npc_driver", driver; max_speed, ground_probe_up, ground_probe_depth);
        Positive.check(
            "npc_driver.max_angular_speed",
            driver.max_angular_speed.to_radians(),
        )?;
        self.check_route()?;
        check_rule!(Positive, "rules.limits", rules.limits; teleport_slack, max_pos);
        Positive.check(
            "rules.limits.max_angular_speed",
            rules.limits.max_angular_speed.to_radians(),
        )?;
        check_rule!(SpeederRaceAboveZero, "rules.limits", rules.limits; measure_window_millis, max_measure_samples);

        for (name, value) in [
            ("rules.limits.speed_margin", rules.limits.speed_margin),
            ("rules.limits.absurd_factor", rules.limits.absurd_factor),
        ] {
            if !value.is_finite() || value < 1.0 {
                return Err(format!("Config value {name} {value} is below 1"));
            }
        }

        if let Some(check) = &rules.boost_check {
            if !check.speed_tolerance.is_finite() || check.speed_tolerance < 1.0 {
                return Err(format!(
                    "Config value rules.boost_check.speed_tolerance {} is below 1",
                    check.speed_tolerance
                ));
            }
        }

        if let Some(reset) = &rules.reset {
            check_rule!(Positive, "rules.reset", reset; stuck_speed, fall_depth);
            check_rule!(SpeederRaceAboveZero, "rules.reset", reset; stuck_millis, fall_millis, flipped_millis);
            check_rule!(NotNegative, "rules.reset", reset; back_distance);
        }

        check_rule!(Positive, "drive", drive; top_speed_mph, speedometer_plain_cap_fill);

        // Client divides by (normal - low) and (high - normal) speeds to get the engine pitch,
        // with no check for zero, so the speeds must rise
        let audio = &self.speeder.audio;
        check_rule!(NotNegative, "speeder.audio", audio; low_pitch_top_speed_share, low_pitch_below_normal, high_pitch_above_normal);
        check_rule!(Finite, "speeder.audio", audio; normal_pitch_top_speed_share, high_pitch_top_speed_share);
        let do_pitch_shares_rise = audio.low_pitch_top_speed_share
            < audio.normal_pitch_top_speed_share
            && audio.normal_pitch_top_speed_share < audio.high_pitch_top_speed_share;
        if !do_pitch_shares_rise {
            return Err(format!(
                "Config values speeder.audio pitch shares {}, {} and {} do not rise",
                audio.low_pitch_top_speed_share,
                audio.normal_pitch_top_speed_share,
                audio.high_pitch_top_speed_share
            ));
        }

        check_rule!(Mph, "drive", drive; top_speed_mph, vertical_speed_cap_mph);
        check_rule!(NotNegative, "drive", drive; optional boost_center_side_friction, boost_center_side_friction_sliding);
        check_rule!(Mph, "drive.boost_caps", drive.boost_caps; mph, step_bonus_mph);

        for (gear_index, gear) in drive.gears.iter().enumerate() {
            for (name, value) in [
                ("shift_mph", gear.shift_mph),
                ("drive_acceleration", gear.drive_acceleration),
                ("brake_deceleration", gear.brake_deceleration),
            ] {
                NotNegative.check(&format!("drive.gears[{gear_index}].{name}"), value)?;
            }
        }

        for preset in &drive.boost_presets {
            check_rule!(Seconds, "drive.boost_presets", preset; duration_seconds, transition_seconds);
            check_rule!(NotNegative, "drive.boost_presets", preset; acceleration);
            check_rule!(Mph, "drive.boost_presets", preset; optional speed_cap_mph);
        }

        check_rule!(
            Positive, "npc_driver", driver;
            follow_lateral_range, max_lateral_acceleration, min_lookahead, lane_blend_distance,
            full_rest_height_speed
        );
        check_rule!(
            NotNegative, "npc_driver", driver;
            lane_change_speed, lane_acceleration, max_lane_slope, follow_slope, finish_deceleration,
            climb_slope, ride_alongside_overspeed, follow_gap_gain, detour_make_up_speed
        );

        for (rule, name, angle) in [
            (
                NotNegative,
                "free_body_key_press_angle",
                driver.free_body_key_press_angle,
            ),
            (NotNegative, "free_body_max_lead", driver.free_body_max_lead),
            (Finite, "free_body_exit_yaw", driver.free_body_exit_yaw),
            (
                Finite,
                "free_body_exit_angular_speed",
                driver.free_body_exit_angular_speed,
            ),
        ] {
            rule.check(&format!("npc_driver.{name}"), angle.to_radians())?;
        }

        check_rule!(
            Finite, "npc_driver", driver;
            rest_height, standing_rest_height, speed_epsilon,
            airborne_clearance, min_clearance_fraction, min_climb_speed, pad_min_ahead, pad_margin, pad_max_lane_shift,
            max_inside_fraction, free_body_min_travel_speed,
            free_body_exit_offset, free_body_exit_slip,
            free_body_reset_drop, free_body_road_max_height_difference, free_body_search_behind,
            free_body_search_ahead, pad_max_height_difference, wall_max_normal_y,
            speed_limit_min_look_ahead, follow_distance, follow_gap, follow_pace_tolerance,
            follow_release_distance, follow_min_speed, ride_alongside_range, ride_alongside_release_range,
            ride_alongside_margin, ride_alongside_lead, avoid_along_margin, avoid_side_margin
        );

        for (npc_index, npc) in self.npcs.iter().enumerate() {
            Positive.check(&format!("npcs[{npc_index}].pace"), npc.pace)?;

            for fork in &npc.forks {
                let Some(laps) = &fork.laps else {
                    continue;
                };
                if let Some(lap) = laps.iter().find(|&&lap| lap < 1 || lap > self.lap_count) {
                    return Err(format!(
                        "NPC {npc_index} has a fork from {} to {} on lap {lap}, but laps are 1 to {}",
                        fork.from, fork.to, self.lap_count
                    ));
                }
            }
        }

        Ok(())
    }

    fn check_relations(&self) -> Result<(), String> {
        let rules = &self.rules;
        let drive = &self.drive;
        let driver = &self.npc_driver;
        let physics = &self.speeder.physics;

        if rules.start_grid_columns == 0 {
            return Err("Config value rules.start_grid_columns is 0".to_string());
        }

        if rules.npc_catch_up_factor == 0 {
            return Err(
                "Config value rules.npc_catch_up_factor is 0: the NPCs would never move"
                    .to_string(),
            );
        }

        // Each NPC's GUID holds the NPC's index in a single byte
        if self.npcs.len() > usize::from(u8::MAX).saturating_add(1) {
            return Err(format!(
                "There are {} NPCs: at most 256 are allowed",
                self.npcs.len()
            ));
        }

        if self.gates.len() < 2 {
            return Err("There are fewer than two gates to detect laps".to_string());
        }

        if rules.max_chain_step > MAX_CONFIG_CHAIN_STEP {
            return Err(format!(
                "Config value rules.max_chain_step {} is above {MAX_CONFIG_CHAIN_STEP}",
                rules.max_chain_step
            ));
        }

        let (mut item_guids, mut config_ids) = (HashSet::new(), HashSet::new());
        for (variant_index, choice) in self.speeder_choices.iter().enumerate() {
            let is_new_item_guid = item_guids.insert(choice.item_guid);
            let is_new_config_id = config_ids.insert(choice.config_id);
            if !is_new_item_guid || !is_new_config_id {
                return Err(format!(
                    "Speeder variant {variant_index} repeats an item_guid or config_id of an earlier one"
                ));
            }
        }

        if i32::try_from(rules.score_time_ceiling_millis).is_err() {
            return Err(format!(
                "Config value rules.score_time_ceiling_millis {} is above {}",
                rules.score_time_ceiling_millis,
                i32::MAX
            ));
        }

        if rules.boost_pad_type == rules.slowdown_pad_type {
            return Err(
                "Config values rules.boost_pad_type and rules.slowdown_pad_type are the same"
                    .to_string(),
            );
        }

        let pad_count = u32::try_from(self.packet_config.boost_pads.len()).unwrap_or(u32::MAX);
        for (name, base) in [
            ("boost_pad_group_base", rules.boost_pad_group_base),
            ("slowdown_pad_group_base", rules.slowdown_pad_group_base),
        ] {
            if base.checked_add(pad_count).is_none() {
                return Err(format!(
                    "Config value rules.{name} {base} with {pad_count} pads is above {}",
                    u32::MAX
                ));
            }
        }

        let slots_needed = rules
            .max_players
            .saturating_sub(1)
            .checked_mul(rules.start_grid_columns)
            .and_then(|slots| slots.checked_add(1));
        let has_too_few_columns = rules.start_grid_columns > self.start_grid.len();
        let has_too_few_slots = slots_needed.is_none_or(|slots| self.start_grid.len() < slots);
        if has_too_few_columns || has_too_few_slots {
            return Err(format!(
                "Start grid has {} slots, but rules.max_players {} with rules.start_grid_columns {} needs {:?}: racers would share a slot",
                self.start_grid.len(),
                rules.max_players,
                rules.start_grid_columns,
                slots_needed
            ));
        }

        let boost_activation_effects = &self.speeder.tail.boost_activation_effects;
        if let Some((expected_chain_step, effect)) = (1..)
            .zip(boost_activation_effects)
            .find(|(expected_chain_step, effect)| effect.chain_step != *expected_chain_step)
        {
            return Err(format!(
                "Config value speeder.tail.boost_activation_effects has chain step {} where chain step {expected_chain_step} belongs: list the steps in order from 1",
                effect.chain_step
            ));
        }

        if rules.score_time_ceiling_millis < self.max_race_millis {
            return Err(format!(
                "Config value rules.score_time_ceiling_millis {} is below max_race_millis {}: late finishers would score 0",
                rules.score_time_ceiling_millis, self.max_race_millis
            ));
        }

        if rules.winning_places as usize > self.packet_config.podium_placement_offsets.len() {
            return Err(format!(
                "Config value rules.winning_places {} is above the {} podium placement offsets",
                rules.winning_places,
                self.packet_config.podium_placement_offsets.len()
            ));
        }

        if driver.ride_alongside_release_range < driver.ride_alongside_range {
            return Err(format!(
                "Config value npc_driver.ride_alongside_release_range {} is below ride_alongside_range {}",
                driver.ride_alongside_release_range, driver.ride_alongside_range
            ));
        }

        let do_impact_tiers_rise = drive.impact_tier_soft_per_mass
            < drive.impact_tier_side_per_mass
            && drive.impact_tier_side_per_mass < drive.impact_tier_hard_per_mass;
        if !do_impact_tiers_rise {
            return Err(
                "Config values drive.impact_tier_*_per_mass must rise from soft to side to hard: the camera shake scale divides by hard - soft"
                    .to_string(),
            );
        }

        if physics.front_wheel_radius != physics.rear_wheel_radius {
            return Err(format!(
                "Config values speeder.physics front_wheel_radius {} and rear_wheel_radius {} differ: short front rays lose contact",
                physics.front_wheel_radius, physics.rear_wheel_radius
            ));
        }

        for npc in &self.npcs {
            let has_variant = self
                .speeder_choices
                .iter()
                .any(|choice| choice.item_guid == npc.speeder_item_guid);
            if !has_variant {
                return Err(format!(
                    "NPC {} rides speeder item {}, which is not one of the speeders' variants",
                    npc.label(),
                    npc.speeder_item_guid
                ));
            }
        }

        // Boost pads only have presets from the first boost step. A slowdown pad can also be hit
        // before any boost, so it needs a preset from `UNBOOSTED_CHAIN_STEP` on
        let pad_chain_steps = |pad_type: u32, first_step: u32| {
            (first_step..=rules.max_chain_step).map(move |chain_step| (pad_type, chain_step))
        };
        for (pad_type, chain_step) in pad_chain_steps(rules.boost_pad_type, 1).chain(
            pad_chain_steps(rules.slowdown_pad_type, UNBOOSTED_CHAIN_STEP),
        ) {
            let has_preset = drive.boost_presets.iter().any(|preset| {
                let last_chain_step = preset.last_chain_step.unwrap_or(preset.chain_step);
                let covers_step = (preset.chain_step..=last_chain_step).contains(&chain_step);
                preset.pad_type == pad_type && covers_step
            });
            if !has_preset {
                return Err(format!(
                    "Config value drive.boost_presets has no preset for pad type {pad_type} at chain step {chain_step}"
                ));
            }
        }
        for preset in &drive.boost_presets {
            if preset.chain_step > rules.max_chain_step {
                return Err(format!(
                    "Config value drive.boost_presets chain step {} is above rules.max_chain_step {}: a racer never reaches it",
                    preset.chain_step, rules.max_chain_step
                ));
            }

            if let Some(last_chain_step) = preset.last_chain_step {
                if !(preset.chain_step..=rules.max_chain_step).contains(&last_chain_step) {
                    return Err(format!(
                        "Config value drive.boost_presets chain step {} has last_chain_step {last_chain_step}, which is not between it and rules.max_chain_step {}",
                        preset.chain_step, rules.max_chain_step
                    ));
                }
            }

            if preset.pad_type == rules.slowdown_pad_type && preset.speed_cap_mph.is_none() {
                return Err(format!(
                    "The slowdown preset at chain step {} leaves out its speed cap, so it would get the boost cap",
                    preset.chain_step
                ));
            }
        }

        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "SpeederRaceStageConfigDefinition")]
pub struct SpeederRaceStageConfig {
    definition: SpeederRaceStageConfigDefinition,
    speeder: SpeederRaceSpeederConfig,
}

impl Deref for SpeederRaceStageConfig {
    type Target = SpeederRaceStageConfigDefinition;

    fn deref(&self) -> &Self::Target {
        &self.definition
    }
}

impl DerefMut for SpeederRaceStageConfig {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.definition
    }
}

impl TryFrom<SpeederRaceStageConfigDefinition> for SpeederRaceStageConfig {
    type Error = String;

    fn try_from(mut definition: SpeederRaceStageConfigDefinition) -> Result<Self, Self::Error> {
        definition.check()?;

        let SpeederRaceStageConfigDefinition {
            drive,
            speeder,
            hits,
            npc_driver,
            ..
        } = &mut definition;
        let audio = speeder.audio.clone();
        let mut speeder = SpeederRaceSpeederConfig::from(&*speeder);
        drive.fill_derived_values(&mut speeder, &audio, hits, npc_driver);

        let highest_ground_speed = SpeederRaceStageConfigDefinition::highest_ground_speed(&speeder);
        definition.max_speed = highest_ground_speed * definition.rules.limits.speed_margin;
        definition.boost_window_seconds = definition.boost_window_seconds(&speeder);

        let highest_mph = highest_ground_speed * KMH_PER_METERS_PER_SECOND / KMH_PER_MPH;
        if !highest_mph.is_finite() || highest_mph > MAX_CONFIG_MPH {
            return Err(format!(
                "The highest speed the boosts reach, {highest_mph} mph, is above {MAX_CONFIG_MPH}"
            ));
        }

        (definition.cruise_speed, definition.boost_speed) = match &definition.rules.boost_check {
            Some(check) => (
                speeder.physics.top_speed_kmh / KMH_PER_METERS_PER_SECOND * check.speed_tolerance,
                highest_ground_speed * check.speed_tolerance,
            ),
            None => (definition.max_speed, definition.max_speed),
        };

        let limits = &definition.rules.limits;
        for (name, value) in [
            (
                "The highest speed times rules.limits.speed_margin",
                definition.max_speed,
            ),
            (
                "The highest speed times rules.limits.speed_margin and absurd_factor",
                definition.max_speed * limits.absurd_factor,
            ),
            (
                "The top speed times rules.boost_check.speed_tolerance",
                definition.cruise_speed,
            ),
            (
                "The highest speed times rules.boost_check.speed_tolerance",
                definition.boost_speed,
            ),
        ] {
            if !value.is_finite() {
                return Err(format!(
                    "{name} is {value} m/s: too large to limit anything"
                ));
            }
        }

        Ok(SpeederRaceStageConfig {
            definition,
            speeder,
        })
    }
}

impl SpeederRaceStageConfig {
    pub fn pad_definitions(&self) -> Vec<SpeederRaceBoostPadDefinition> {
        self.packet_config
            .boost_pads
            .iter()
            .zip(0..)
            .map(|(pad, pad_index)| pad.pad_definition(&self.rules, pad_index))
            .collect()
    }

    pub fn check_max_players(&self, max_players: u32) -> Result<(), String> {
        match usize::try_from(max_players).is_ok_and(|players| players <= self.rules.max_players) {
            true => Ok(()),
            false => Err(format!(
                "the stage lets in {max_players} players, but rules.max_players is {}: they would share start grid slots",
                self.rules.max_players
            )),
        }
    }

    pub fn speeder_item_guids(&self) -> Vec<i32> {
        self.speeder_choices
            .iter()
            .map(|choice| choice.item_guid)
            .collect()
    }

    pub fn track_bvh(&self, bvhs: &HashMap<String, Arc<Bvh>>) -> Option<Arc<Bvh>> {
        bvhs.get(self.track_bvh_name.as_ref()?).cloned()
    }

    pub fn load_course(
        &self,
        stage_guid: i32,
        graphs: &HashMap<String, Arc<SpeederRaceRacingGraphData>>,
        bvhs: &HashMap<String, Arc<Bvh>>,
    ) -> Result<SpeederRaceCourse, ConfigError> {
        let Some(course) = self.course(graphs) else {
            return Err(ConfigError::ConstraintViolated(format!(
                "Speeder Race stage {stage_guid} has no usable racing graph {}: it is missing or cannot be driven, or the gates do not lie once round its loop",
                self.racing_graph_name
            )));
        };

        let road_closure_not_in_graph = self
            .packet_config
            .scripts
            .iter()
            .flat_map(|script| &script.road_closures)
            .find(|road_closure| {
                course
                    .graph
                    .edge_between(road_closure.from, road_closure.to)
                    .is_none()
            });
        if let Some(road_closure) = road_closure_not_in_graph {
            return Err(ConfigError::ConstraintViolated(format!(
                "Speeder Race stage {stage_guid} closes road {} to {}, which is not an edge of the racing graph",
                road_closure.from, road_closure.to
            )));
        }

        if let Some(name) = &self.track_bvh_name {
            if !bvhs.contains_key(name) {
                info!(
                    "Speeder Race stage {stage_guid} has no BVH {name}. Defaulting to no walls or ground for hit NPCs."
                );
            }
        }

        Ok(course)
    }

    pub fn course(
        &self,
        graphs: &HashMap<String, Arc<SpeederRaceRacingGraphData>>,
    ) -> Option<SpeederRaceCourse> {
        SpeederRaceCourse::new(
            graphs.get(&self.racing_graph_name)?,
            &self.pad_definitions(),
            &self.npc_driver,
            &self.gates,
        )
    }

    pub fn max_race_time(&self) -> Duration {
        Duration::from_millis(self.max_race_millis.into())
    }

    pub fn podium_delay(&self) -> Duration {
        Duration::from_millis(self.podium_delay_millis.into())
    }

    // Whether the countdown script has the trigger enabled at this race time. When two steps fire
    // at the same time, the later one wins, as the client applies it last
    fn force_trigger_enabled(
        &self,
        trigger: &SpeederRaceForceTriggerConfig,
        race_time: Duration,
    ) -> bool {
        let script_seconds = race_time.saturating_add(COUNTDOWN).as_secs_f32();
        let Some(name) = &self.packet_config.countdown_script_name else {
            return trigger.enabled;
        };

        self.packet_config
            .scripts
            .iter()
            .filter(|script| &script.name == name)
            .flat_map(|script| &script.steps)
            .filter(|step| {
                let toggles_force_trigger =
                    step.step_type == SpeederRaceScriptStepType::SetForceTriggerEnabled;
                let targets_trigger = step.target_name == trigger.name;
                let has_fired = step.fire_seconds < script_seconds;
                toggles_force_trigger && targets_trigger && has_fired
            })
            .max_by(|step1, step2| step1.fire_seconds.total_cmp(&step2.fire_seconds))
            .map_or(trigger.enabled, |step| step.enabled)
    }
}

#[derive(Clone, Debug)]
enum SpeederRacePhase {
    Loading,
    Countdown { timer: MinigameCountdown },
    Racing,
    GameOver,
}

// Declared in standing order: finishers, then racers still on the course, then those who gave up
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum SpeederRaceFinishStatus {
    Finished(Duration),
    #[default]
    Racing,
    DidNotFinish,
}

#[derive(Clone, Debug, Default)]
struct SpeederRaceProgress {
    laps: u32,
    next_gate_index: usize,
    lap_started: Duration,
    best_lap: Option<Duration>,
    status: SpeederRaceFinishStatus,
}

impl SpeederRaceProgress {
    pub fn finish_time(&self) -> Option<Duration> {
        match self.status {
            SpeederRaceFinishStatus::Finished(finish) => Some(finish),
            _ => None,
        }
    }

    pub fn is_finished(&self) -> bool {
        self.finish_time().is_some()
    }

    pub fn did_not_finish(&self) -> bool {
        self.status == SpeederRaceFinishStatus::DidNotFinish
    }

    pub fn update_lap_progress(
        &mut self,
        gates: &[SpeederRaceGate],
        previous: Vec2,
        current: Vec2,
        race_time: Duration,
        min_lap_time: Duration,
    ) -> bool {
        let Some(finish_index) = gates.len().checked_sub(1) else {
            return false;
        };

        let crosses =
            |gate: &SpeederRaceGate| segments_cross(previous, current, gate.start, gate.end);
        while self.next_gate_index < finish_index && crosses(&gates[self.next_gate_index]) {
            self.next_gate_index = self.next_gate_index.saturating_add(1);
        }

        let lap_time = race_time.saturating_sub(self.lap_started);
        if self.next_gate_index != finish_index
            || !crosses(&gates[finish_index])
            || lap_time < min_lap_time
        {
            return false;
        }

        self.laps = self.laps.saturating_add(1);
        self.best_lap = Some(
            self.best_lap
                .map_or(lap_time, |best_lap| best_lap.min(lap_time)),
        );
        self.next_gate_index = 0;
        self.lap_started = race_time;
        true
    }
}

#[derive(Clone, Debug, Default)]
struct SpeederRaceWrongWayDetector {
    backwards_since: Option<Duration>,
    is_active: bool,
}

impl SpeederRaceWrongWayDetector {
    pub fn update(
        &mut self,
        config: &SpeederRaceWrongWayConfig,
        graph: &SpeederRaceRacingGraph,
        pos: Vec3,
        speed: Vec3,
        race_time: Duration,
    ) -> bool {
        let Some(road_yaw_radians) = graph.find_road_yaw(pos) else {
            return false;
        };

        let forward_speed = speed
            .xz()
            .dot(horizontal_forward_from_yaw(road_yaw_radians));
        let was_active = self.is_active;
        if forward_speed > config.min_speed {
            self.backwards_since = None;
            self.is_active = false;
        } else if forward_speed < -config.min_speed {
            let backwards_start = *self.backwards_since.get_or_insert(race_time);
            if race_time.saturating_sub(backwards_start)
                >= Duration::from_millis(config.set_millis.into())
            {
                self.is_active = true;
            }
        } else {
            self.backwards_since = None;
        }

        self.is_active != was_active
    }
}

#[derive(Clone, Debug, Default)]
struct SpeederRacePlayerMotionMeter {
    samples: VecDeque<SpeederRaceMotionSample>,
    measured_motion: SpeederRaceMotion,
}

impl SpeederRacePlayerMotionMeter {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn measure(
        &mut self,
        sent_at: Duration,
        pos: Vec2,
        yaw_radians: f32,
        limits: &SpeederRaceLimitsConfig,
    ) -> SpeederRaceMotion {
        let window = Duration::from_millis(limits.measure_window_millis.into());
        if let Some(newest_index_outside_window) = self
            .samples
            .iter()
            .rposition(|sample| sent_at.saturating_sub(sample.sent_at) >= window)
        {
            let base_sample = self.samples[newest_index_outside_window];
            let elapsed_secs = sent_at.saturating_sub(base_sample.sent_at).as_secs_f32();
            self.measured_motion = SpeederRaceMotion {
                speed: (pos - base_sample.pos) / elapsed_secs,
                angular_speed: normalize_angle(yaw_radians - base_sample.yaw_radians)
                    / elapsed_secs,
            };
            self.samples.drain(..newest_index_outside_window);
        }

        if self.samples.len() >= limits.max_measure_samples {
            self.samples.pop_front();
        }
        self.samples.push_back(SpeederRaceMotionSample {
            sent_at,
            pos,
            yaw_radians,
        });

        self.measured_motion
    }
}

#[derive(Clone, Copy, Debug)]
struct SpeederRaceMotionSample {
    sent_at: Duration,
    pos: Vec2,
    yaw_radians: f32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct SpeederRaceMotion {
    speed: Vec2,
    angular_speed: f32,
}

#[derive(Clone, Copy, Debug)]
struct SpeederRacePlayerBody {
    hull: SpeederRaceHull,
    speed: Vec2,
    angular_speed: f32,
}

#[derive(Clone, Copy, Debug)]
struct SpeederRaceResetTarget {
    pos: Vec3,
    yaw_radians: f32,
}

#[derive(Clone, Copy, Debug)]
struct SpeederRaceResetRequest {
    target: SpeederRaceResetTarget,
    reason: &'static str,
}

#[derive(Clone, Debug, Default)]
struct SpeederRaceResetWatch {
    dropping_since: Option<Duration>,
    stuck_since: Option<Duration>,
    fallen_since: Option<Duration>,
    flipped_since: Option<Duration>,
    next_check: Option<MinigameCountdown>,
    last_reset: Option<MinigameStopwatch>,
    ignore_until: Option<MinigameCountdown>,
}

impl SpeederRaceResetWatch {
    pub fn clear_timers(&mut self) {
        self.dropping_since = None;
        self.stuck_since = None;
        self.fallen_since = None;
        self.flipped_since = None;
        self.next_check = None;
    }
}

#[derive(Clone, Debug)]
struct SpeederRacePlayer {
    guid: u32,
    name: String,
    start_grid_slot_index: usize,
    server_state: SpeederRaceServerState,
    progress: SpeederRaceProgress,
    last_pos: Option<Vec3>,
    pending_update: Option<SpeederRaceClientUpdateSpeeder>,
    // A contact counts down while the client repeats it, so one with more time left is a new hit
    remaining_contact_seconds_by_guid: HashMap<u64, f32>,
    last_speed: Option<Vec2>,
    last_angular_speed: Option<f32>,
    motion: SpeederRacePlayerMotionMeter,
    body: Option<SpeederRacePlayerBody>,
    wrong_way: SpeederRaceWrongWayDetector,
    speeder_choice_index: Option<usize>,
    owned_speeders: Vec<i32>,
    rider_reset: Option<MinigameCountdown>,
    last_relayed_sequence_number: u64,
    podium_timer: Option<MinigameCountdown>,
    has_left: bool,
    state: Option<SpeederRaceClientState>,
    pending_leaver_guids: Vec<u64>,
    departed_rider_add_packets: Vec<Vec<u8>>,
    last_pos_sent_at: Option<Duration>,
    last_pos_uptime_millis: Option<u64>,
    remaining_teleport_slack: f32,
    boost_believed_during: Option<Range<Duration>>,
    last_boost_pad_seen_at: Option<Duration>,
    last_boost_checked: Option<(Vec3, Duration)>,
    last_update_received_at: Option<Duration>,
    last_dropped_update: Option<SpeederRaceDroppedUpdate>,
    is_dropping_updates: bool,
    reset_watch: SpeederRaceResetWatch,
}

#[derive(Clone, Copy, Debug)]
struct SpeederRaceDroppedUpdate {
    reason: &'static str,
    sent_at: Duration,
}

impl SpeederRacePlayer {
    pub fn record_dropped_update(&mut self, reason: &'static str, sent_at: Duration) {
        self.last_dropped_update = Some(SpeederRaceDroppedUpdate { reason, sent_at });
    }

    pub fn new(guid: u32, name: String, start_grid_slot_index: usize) -> Self {
        SpeederRacePlayer {
            guid,
            name,
            start_grid_slot_index,
            server_state: SpeederRaceServerState::WaitingForClientsReady,
            progress: SpeederRaceProgress::default(),
            last_pos: None,
            pending_update: None,
            remaining_contact_seconds_by_guid: HashMap::new(),
            last_speed: None,
            last_angular_speed: None,
            motion: SpeederRacePlayerMotionMeter::default(),
            body: None,
            wrong_way: SpeederRaceWrongWayDetector::default(),
            speeder_choice_index: None,
            owned_speeders: Vec::new(),
            rider_reset: None,
            last_relayed_sequence_number: 0,
            podium_timer: None,
            has_left: false,
            state: None,
            pending_leaver_guids: Vec::new(),
            departed_rider_add_packets: Vec::new(),
            last_pos_sent_at: None,
            last_pos_uptime_millis: None,
            remaining_teleport_slack: 0.0,
            boost_believed_during: None,
            last_boost_pad_seen_at: None,
            last_boost_checked: None,
            last_update_received_at: None,
            last_dropped_update: None,
            is_dropping_updates: false,
            reset_watch: SpeederRaceResetWatch::default(),
        }
    }

    // Updates held up by the network arrive together, so time them by the client's clock. The
    // result never passes the server's clock to prevent cheating
    pub fn estimate_sent_at(&self, uptime_millis: u64, received_at: Duration) -> Duration {
        match (self.last_pos_sent_at, self.last_pos_uptime_millis) {
            (Some(last_sent_at), Some(last_uptime_millis)) => {
                let Some(gap_millis) = uptime_millis.checked_sub(last_uptime_millis) else {
                    return received_at;
                };
                last_sent_at
                    .saturating_add(Duration::from_millis(gap_millis))
                    .min(received_at)
            }
            _ => received_at,
        }
    }

    pub fn is_viewing_podium(&self) -> bool {
        self.server_state >= SpeederRaceServerState::RaceFinished
    }

    pub fn should_view_podium(&self, now: Instant) -> bool {
        let finished = self.progress.is_finished();
        let is_podium_wait_over = self
            .podium_timer
            .as_ref()
            .is_none_or(|timer| timer.time_until_next_event(now).is_zero());
        self.progress.did_not_finish() || (finished && is_podium_wait_over)
    }

    pub fn is_racing(&self) -> bool {
        !self.has_left
            && !self.is_viewing_podium()
            && self.progress.status == SpeederRaceFinishStatus::Racing
    }

    pub fn has_all_speeders(&self) -> bool {
        self.state > Some(SpeederRaceClientState::ClientsReady)
    }

    pub fn pause_or_resume(&mut self, pause: bool, now: Instant) {
        [
            &mut self.podium_timer,
            &mut self.rider_reset,
            &mut self.reset_watch.ignore_until,
            &mut self.reset_watch.next_check,
        ]
        .into_iter()
        .flatten()
        .for_each(|timer| timer.pause_or_resume(pause, now));

        if let Some(timer) = &mut self.reset_watch.last_reset {
            timer.pause_or_resume(pause, now);
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct SpeederRaceRoadLineSample {
    pos: Vec3,
    yaw_radians: f32,
    curvature: f32,
    half_width: f32,
    // None on road that has no way to or from the loop
    progress: Option<SpeederRaceGraphSampleProgress>,
}

impl SpeederRaceRoadLineSample {
    // Negative behind the sample
    pub fn find_offset_along_road(&self, pos: Vec3) -> f32 {
        (pos - self.pos).dot(forward_from_yaw(self.yaw_radians))
    }

    // Positive to the right of the road
    pub fn find_sideways_offset(&self, pos: Vec3) -> f32 {
        (pos - self.pos).dot(right_from_yaw(self.yaw_radians))
    }

    pub fn find_pos_beside(&self, sideways_offset: f32) -> Vec3 {
        self.pos + right_from_yaw(self.yaw_radians) * sideways_offset
    }

    pub fn is_within_width(&self, pos: Vec3) -> bool {
        self.find_sideways_offset(pos).abs() <= self.half_width
    }
}

// How far through the lap a sample is. Roads between the same two points differ in length but must
// gain the same progress, so it isn't a distance
#[derive(Clone, Copy, Debug)]
struct SpeederRaceGraphSampleProgress {
    segment_index: usize,
    value: f32,
    // Gain to the next sample. The last sample of an edge copies the one before it
    change_per_sample: f32,
}

#[derive(Clone, Debug)]
struct SpeederRaceGraphEdgePad {
    distance_along_edge: f32,
    sideways_offset: f32,
    height: f32,
    radius: f32,
    slows_down: bool,
}

struct SpeederRaceCurvePoint {
    pos: Vec3,
    yaw_radians: f32,
    half_width: f32,
    traveled: f32,
}

fn sample_racing_graph_edge(
    points: &[SpeederRaceRacingGraphPoint],
    from_point_index: usize,
    to_point_index: usize,
    route: &SpeederRaceRouteConfig,
) -> SpeederRaceGraphEdge {
    let (from, to) = (&points[from_point_index], &points[to_point_index]);
    let (from_pos, to_pos) = (Vec2::new(from.x, from.z), Vec2::new(to.x, to.z));
    let chord_len = from_pos.distance(to_pos).max(f32::EPSILON);
    let from_tangent = horizontal_forward_from_yaw(from.yaw.to_radians()) * chord_len;
    let to_tangent = horizontal_forward_from_yaw(to.yaw.to_radians()) * chord_len;
    let curve_step_count = ((chord_len / route.edge_curve_step).ceil() as usize)
        .clamp(route.edge_min_curve_steps, route.edge_max_curve_steps);

    let mut curve_points: Vec<SpeederRaceCurvePoint> =
        Vec::with_capacity(curve_step_count.saturating_add(1));
    let mut traveled = 0.0;
    for step_index in 0..=curve_step_count {
        let fraction = step_index as f32 / curve_step_count as f32;
        let fraction_squared = fraction * fraction;
        let fraction_cubed = fraction_squared * fraction;
        let (from_pos_weight, from_tangent_weight, to_pos_weight, to_tangent_weight) = (
            2.0 * fraction_cubed - 3.0 * fraction_squared + 1.0,
            fraction_cubed - 2.0 * fraction_squared + fraction,
            -2.0 * fraction_cubed + 3.0 * fraction_squared,
            fraction_cubed - fraction_squared,
        );
        let (
            from_pos_weight_rate,
            from_tangent_weight_rate,
            to_pos_weight_rate,
            to_tangent_weight_rate,
        ) = (
            6.0 * fraction_squared - 6.0 * fraction,
            3.0 * fraction_squared - 4.0 * fraction + 1.0,
            -6.0 * fraction_squared + 6.0 * fraction,
            3.0 * fraction_squared - 2.0 * fraction,
        );

        let horizontal_pos = from_pos_weight * from_pos
            + from_tangent_weight * from_tangent
            + to_pos_weight * to_pos
            + to_tangent_weight * to_tangent;
        let derivative = from_pos_weight_rate * from_pos
            + from_tangent_weight_rate * from_tangent
            + to_pos_weight_rate * to_pos
            + to_tangent_weight_rate * to_tangent;
        let pos = Vec3::new(
            horizontal_pos.x,
            from.y.lerp(to.y, fraction),
            horizontal_pos.y,
        );
        let width = from.width.lerp(to.width, to_pos_weight);

        if let Some(previous_point) = curve_points.last() {
            traveled += horizontal(pos - previous_point.pos).length();
        }
        curve_points.push(SpeederRaceCurvePoint {
            pos,
            yaw_radians: derivative.x.atan2(derivative.y),
            half_width: width / 2.0,
            traveled,
        });
    }

    let len = traveled.max(f32::EPSILON);
    let intervals = ((len / route.edge_sample_spacing).round() as usize).max(1);
    let spacing = len / intervals as f32;
    let mut samples: Vec<SpeederRaceRoadLineSample> = (0..=intervals)
        .map(|sample_index| {
            let sample_traveled = sample_index as f32 * spacing;
            let next_point_index = curve_points
                .partition_point(|point| point.traveled <= sample_traveled)
                .clamp(1, curve_points.len().saturating_sub(1));
            let (previous_point, next_point) = (
                &curve_points[next_point_index.saturating_sub(1)],
                &curve_points[next_point_index],
            );
            let step_len = (next_point.traveled - previous_point.traveled).max(f32::EPSILON);
            let fraction = ((sample_traveled - previous_point.traveled) / step_len).clamp(0.0, 1.0);

            SpeederRaceRoadLineSample {
                pos: previous_point.pos.lerp(next_point.pos, fraction),
                yaw_radians: lerp_yaw_radians(
                    previous_point.yaw_radians,
                    next_point.yaw_radians,
                    fraction,
                ),
                curvature: 0.0,
                half_width: previous_point
                    .half_width
                    .lerp(next_point.half_width, fraction),
                progress: None,
            }
        })
        .collect();

    let last_index = samples.len().saturating_sub(1);
    let mut curvatures: Vec<f32> = (0..=last_index)
        .map(|sample_index| {
            let (previous_index, next_index) = (
                sample_index.saturating_sub(1),
                sample_index.saturating_add(1).min(last_index),
            );
            normalize_angle(samples[next_index].yaw_radians - samples[previous_index].yaw_radians)
                / (next_index.saturating_sub(previous_index) as f32 * spacing)
        })
        .collect();

    for _ in 0..route.curvature_smoothing_passes {
        curvatures = (0..=last_index)
            .map(|sample_index| {
                route.curvature_smoothing_side_weight * curvatures[sample_index.saturating_sub(1)]
                    + (1.0 - 2.0 * route.curvature_smoothing_side_weight) * curvatures[sample_index]
                    + route.curvature_smoothing_side_weight
                        * curvatures[sample_index.saturating_add(1).min(last_index)]
            })
            .collect();
    }

    for (sample, curvature) in samples.iter_mut().zip(curvatures) {
        sample.curvature = curvature;
    }

    SpeederRaceGraphEdge {
        from_point_index,
        to_point_index,
        len,
        spacing,
        samples,
        pads: Vec::new(),
    }
}

#[derive(Clone, Copy, Debug)]
struct SpeederRaceEdgePosition {
    edge_index: usize,
    distance_along_edge: f32,
}

#[derive(Clone, Copy, Debug)]
struct SpeederRaceEdgeIndices {
    from_point_index: usize,
    edge_index: usize,
}

#[derive(Clone, Debug)]
struct SpeederRaceGraphEdge {
    from_point_index: usize,
    to_point_index: usize,
    len: f32,
    spacing: f32,
    samples: Vec<SpeederRaceRoadLineSample>,
    pads: Vec<SpeederRaceGraphEdgePad>,
}

impl SpeederRaceGraphEdge {
    pub fn find_distance_along_edge(&self, sample_index: usize, pos: Vec3) -> f32 {
        sample_index as f32 * self.spacing + self.samples[sample_index].find_offset_along_road(pos)
    }

    pub fn sample_at(&self, distance: f32) -> SpeederRaceRoadLineSample {
        let sample_position = (distance / self.spacing).max(0.0);
        let sample_index =
            (sample_position.floor() as usize).min(self.samples.len().saturating_sub(2));
        let fraction = (sample_position - sample_index as f32).clamp(0.0, 1.0);
        let (from, to) = (
            &self.samples[sample_index],
            &self.samples[sample_index.saturating_add(1)],
        );

        SpeederRaceRoadLineSample {
            pos: from.pos.lerp(to.pos, fraction),
            yaw_radians: lerp_yaw_radians(from.yaw_radians, to.yaw_radians, fraction),
            curvature: from.curvature.lerp(to.curvature, fraction),
            half_width: from.half_width.lerp(to.half_width, fraction),
            progress: from
                .progress
                .map(|progress| SpeederRaceGraphSampleProgress {
                    value: progress.value + progress.change_per_sample * fraction,
                    ..progress
                }),
        }
    }
}

#[derive(Clone, Debug)]
struct SpeederRacePosTree<const K: usize> {
    tree: Option<ImmutableKdTree<f32, usize, K, 32>>,
}

impl<const K: usize> SpeederRacePosTree<K> {
    pub fn new(positions: &[[f32; K]]) -> Self {
        SpeederRacePosTree {
            tree: (!positions.is_empty()).then(|| ImmutableKdTree::new_from_slice(positions)),
        }
    }

    // Sorted so that ties go the same way however the tree is arranged. Searches slightly past
    // `radius`, as rounding could otherwise drop a position on the edge. Callers check distances
    // themselves
    pub fn indices_within(&self, pos: [f32; K], radius: f32) -> Vec<usize> {
        let reach = radius + POS_TREE_SEARCH_MARGIN;
        self.indices_within_squared(pos, reach * reach)
    }

    pub fn nearest_indices(&self, pos: [f32; K]) -> Vec<usize> {
        let Some(tree) = &self.tree else {
            return Vec::new();
        };
        if !pos.iter().all(|axis| axis.is_finite()) {
            return Vec::new();
        }

        let nearest = tree.nearest_one::<SquaredEuclidean>(&pos);
        let reach = nearest.distance.sqrt() + POS_TREE_SEARCH_MARGIN;
        // Far away, adding the margin may not change an f32, so add a fraction of the distance
        let radius_squared =
            (reach * reach).max(nearest.distance * (1.0 + POS_TREE_SEARCH_FRACTION));
        self.indices_within_squared(pos, radius_squared)
    }

    fn indices_within_squared(&self, pos: [f32; K], radius_squared: f32) -> Vec<usize> {
        let Some(tree) = &self.tree else {
            return Vec::new();
        };
        if !pos.iter().all(|axis| axis.is_finite()) {
            return Vec::new();
        }

        let mut indices: Vec<usize> = tree
            .within_unsorted::<SquaredEuclidean>(&pos, radius_squared)
            .into_iter()
            .map(|neighbor| neighbor.item)
            .collect();
        indices.sort_unstable();
        indices
    }
}

#[derive(Debug)]
struct SpeederRaceGraphSampleSet {
    graph_sample_indices: Vec<usize>,
    samples_by_pos: SpeederRacePosTree<2>,
}

impl SpeederRaceGraphSampleSet {
    pub fn new(samples: impl Iterator<Item = (usize, Vec3)>) -> Self {
        let (graph_sample_indices, positions): (Vec<usize>, Vec<[f32; 2]>) = samples
            .map(|(graph_sample_index, pos)| (graph_sample_index, [pos.x, pos.z]))
            .unzip();
        SpeederRaceGraphSampleSet {
            graph_sample_indices,
            samples_by_pos: SpeederRacePosTree::new(&positions),
        }
    }

    pub fn find_graph_sample_indices_within(&self, pos: Vec2, radius: f32) -> Vec<usize> {
        self.samples_by_pos
            .indices_within(pos.to_array(), radius)
            .into_iter()
            .map(|set_sample_index| self.graph_sample_indices[set_sample_index])
            .collect()
    }

    pub fn find_nearest_graph_sample_indices(&self, pos: Vec2) -> Vec<usize> {
        self.samples_by_pos
            .nearest_indices(pos.to_array())
            .into_iter()
            .map(|set_sample_index| self.graph_sample_indices[set_sample_index])
            .collect()
    }
}

#[derive(Debug)]
struct SpeederRaceGraphSampleLookup {
    edge_and_sample_indices: Vec<(usize, usize)>,
    all_samples: SpeederRaceGraphSampleSet,
    max_sample_reach: f32,
}

impl SpeederRaceGraphSampleLookup {
    pub fn new(edges: &[SpeederRaceGraphEdge]) -> Self {
        let samples = || edges.iter().flat_map(|edge| edge.samples.iter());
        let edge_and_sample_indices = edges
            .iter()
            .enumerate()
            .flat_map(|(edge_index, edge)| {
                (0..edge.samples.len()).map(move |sample_index| (edge_index, sample_index))
            })
            .collect();
        let all_samples =
            SpeederRaceGraphSampleSet::new(samples().map(|sample| sample.pos).enumerate());

        let max_sample_reach = edges
            .iter()
            .flat_map(|edge| {
                edge.samples
                    .iter()
                    .map(|sample| edge.spacing + sample.half_width)
            })
            .fold(0.0, f32::max);

        SpeederRaceGraphSampleLookup {
            edge_and_sample_indices,
            all_samples,
            max_sample_reach,
        }
    }
}

#[derive(Debug)]
struct SpeederRaceRacingGraph {
    route: SpeederRaceRouteConfig,
    edges: Vec<SpeederRaceGraphEdge>,
    point_indices: HashMap<u32, usize>,
    incoming_edge_indices: Vec<Vec<usize>>,
    outgoing_edge_indices: Vec<Vec<usize>>,
    start_grid_point_index: usize,
    loop_start_point_index: usize,
    loop_distances: SpeederRaceLoopDistances,
    loop_len: f32,
    lookup: SpeederRaceGraphSampleLookup,
}

impl SpeederRaceRacingGraph {
    pub fn new(
        data: &SpeederRaceRacingGraphData,
        pads: &[SpeederRaceBoostPadDefinition],
        driver: &SpeederRaceNpcDriverConfig,
    ) -> Option<Self> {
        let point_indices: HashMap<u32, usize> = data
            .points
            .iter()
            .enumerate()
            .map(|(point_index, point)| (point.id, point_index))
            .collect();
        let start_grid_point_index = *point_indices.get(&data.start_grid)?;
        let loop_start_point_index = *point_indices.get(&data.loop_start)?;

        let mut edges = Vec::new();
        let mut incoming_edge_indices = vec![Vec::new(); data.points.len()];
        let mut outgoing_edge_indices = vec![Vec::new(); data.points.len()];

        for [from_id, to_id] in &data.edges {
            let (from, to) = (*point_indices.get(from_id)?, *point_indices.get(to_id)?);
            incoming_edge_indices[to].push(edges.len());
            outgoing_edge_indices[from].push(edges.len());
            edges.push(sample_racing_graph_edge(
                &data.points,
                from,
                to,
                &driver.route,
            ));
        }

        let loop_distances = find_loop_distances(
            &edges,
            &incoming_edge_indices,
            &outgoing_edge_indices,
            loop_start_point_index,
        );
        let loop_len = edges
            .iter()
            .filter(|edge| edge.to_point_index == loop_start_point_index)
            .map(|edge| loop_distances.from_start[edge.from_point_index] + edge.len)
            .fold(f32::INFINITY, f32::min);
        let has_dead_end = edges
            .iter()
            .any(|edge| outgoing_edge_indices[edge.to_point_index].is_empty());
        if !loop_distances.to_start[start_grid_point_index].is_finite() || has_dead_end {
            return None;
        }

        let lookup = SpeederRaceGraphSampleLookup::new(&edges);
        add_pads_to_edges(&mut edges, &lookup, pads, driver);

        Some(SpeederRaceRacingGraph {
            route: driver.route.clone(),
            edges,
            point_indices,
            incoming_edge_indices,
            outgoing_edge_indices,
            start_grid_point_index,
            loop_start_point_index,
            loop_distances,
            loop_len,
            lookup,
        })
    }

    pub fn edge_between(&self, from_id: u32, to_id: u32) -> Option<SpeederRaceEdgeIndices> {
        let (from, to) = (
            *self.point_indices.get(&from_id)?,
            *self.point_indices.get(&to_id)?,
        );

        self.outgoing_edge_indices[from]
            .iter()
            .find(|edge| self.edges[**edge].to_point_index == to)
            .map(|edge| SpeederRaceEdgeIndices {
                from_point_index: from,
                edge_index: *edge,
            })
    }

    pub fn sample(&self, index: usize) -> &SpeederRaceRoadLineSample {
        let (edge_index, sample_index) = self.lookup.edge_and_sample_indices[index];
        &self.edges[edge_index].samples[sample_index]
    }

    pub fn find_road_yaw(&self, pos: Vec3) -> Option<f32> {
        self.find_sample_under(pos, &self.lookup.all_samples)
            .map(|graph_sample_index| self.sample(graph_sample_index).yaw_radians)
    }

    pub fn nearest_road_height(&self, pos: Vec3) -> Option<f32> {
        self.find_nearest_sample(pos.xz(), &self.lookup.all_samples)
            .map(|graph_sample_index| self.sample(graph_sample_index).pos.y)
    }

    pub fn road_under(
        &self,
        pos: Vec3,
        max_height_difference: f32,
    ) -> Option<SpeederRaceEdgePosition> {
        let samples_on_road = self
            .find_samples_on_road(pos)
            .filter(|&graph_sample_index| {
                (pos.y - self.sample(graph_sample_index).pos.y).abs() <= max_height_difference
            });
        self.edge_position_nearest(pos, samples_on_road)
    }

    pub fn highest_open_road_below(
        &self,
        pos: Vec3,
        closed_edge_indices: &[usize],
    ) -> Option<SpeederRaceEdgePosition> {
        let samples_below: Vec<usize> = self
            .find_samples_on_road(pos)
            .filter(|&graph_sample_index| {
                let (edge_index, _) = self.lookup.edge_and_sample_indices[graph_sample_index];
                !closed_edge_indices.contains(&edge_index)
                    && self.sample(graph_sample_index).pos.y <= pos.y
            })
            .collect();
        let top_height = samples_below
            .iter()
            .map(|&graph_sample_index| self.sample(graph_sample_index).pos.y)
            .max_by(f32::total_cmp)?;
        let top_samples = samples_below.into_iter().filter(|&graph_sample_index| {
            self.sample(graph_sample_index).pos.y
                >= top_height - SAME_ROAD_LEVEL_MAX_HEIGHT_DIFFERENCE
        });
        self.edge_position_nearest(pos, top_samples)
    }

    fn find_samples_on_road(&self, pos: Vec3) -> impl Iterator<Item = usize> + '_ {
        self.find_samples_in_reach(pos.xz(), &self.lookup.all_samples)
            .filter(move |&graph_sample_index| {
                let (edge_index, _) = self.lookup.edge_and_sample_indices[graph_sample_index];
                let sample = self.sample(graph_sample_index);
                sample.progress.is_some()
                    && sample.find_offset_along_road(pos).abs() <= self.edges[edge_index].spacing
                    && sample.is_within_width(pos)
            })
    }

    fn edge_position_nearest(
        &self,
        pos: Vec3,
        graph_sample_indices: impl Iterator<Item = usize>,
    ) -> Option<SpeederRaceEdgePosition> {
        let graph_sample_index = self.pick_nearest_sample(pos.xz(), graph_sample_indices)?;

        let (edge_index, sample_index) = self.lookup.edge_and_sample_indices[graph_sample_index];
        let edge = &self.edges[edge_index];
        let distance_along_edge = edge.find_distance_along_edge(sample_index, pos);
        Some(SpeederRaceEdgePosition {
            edge_index,
            distance_along_edge: distance_along_edge.clamp(0.0, edge.len),
        })
    }

    pub fn find_progress(&self, pos: Vec3, sample_set: &SpeederRaceGraphSampleSet) -> Option<f32> {
        let graph_sample_index = self.find_sample_under(pos, sample_set)?;
        let (edge_index, sample_index) = self.lookup.edge_and_sample_indices[graph_sample_index];
        let edge = &self.edges[edge_index];
        let sample = &edge.samples[sample_index];
        let progress = sample.progress?;
        let samples_ahead = (sample.find_offset_along_road(pos) / edge.spacing).clamp(-1.0, 1.0);
        let previous_progress = sample_index
            .checked_sub(1)
            .filter(|_| samples_ahead < 0.0)
            .and_then(|previous_index| edge.samples[previous_index].progress);
        let change_per_sample = previous_progress.unwrap_or(progress).change_per_sample;
        Some(progress.value + change_per_sample * samples_ahead)
    }

    // Roads pass over one another, so only the highest level under the position is matched, and on
    // that level, roads that the position is within the width of come before ones beside it. A
    // position that isn't over a road is matched to the nearest one
    pub fn find_sample_under(
        &self,
        pos: Vec3,
        sample_set: &SpeederRaceGraphSampleSet,
    ) -> Option<usize> {
        let horizontal_pos = pos.xz();
        let samples_under: Vec<usize> = self
            .find_samples_in_reach(horizontal_pos, sample_set)
            .filter(|&graph_sample_index| {
                self.sample(graph_sample_index).pos.y <= pos.y + MAX_ROAD_HEIGHT_ABOVE_PLAYER
            })
            .collect();
        let Some(top_height) = samples_under
            .iter()
            .map(|&graph_sample_index| self.sample(graph_sample_index).pos.y)
            .max_by(f32::total_cmp)
        else {
            return self.find_nearest_sample(horizontal_pos, sample_set);
        };

        let (samples_within_width, samples_beside): (Vec<usize>, Vec<usize>) = samples_under
            .into_iter()
            .filter(|&graph_sample_index| {
                self.sample(graph_sample_index).pos.y
                    >= top_height - SAME_ROAD_LEVEL_MAX_HEIGHT_DIFFERENCE
            })
            .partition(|&graph_sample_index| self.sample(graph_sample_index).is_within_width(pos));
        self.pick_nearest_sample(horizontal_pos, samples_within_width.into_iter())
            .or_else(|| self.pick_nearest_sample(horizontal_pos, samples_beside.into_iter()))
    }

    // Walks back along the road from a sample. Where roads merge, it takes the one nearer `pos`
    pub fn find_sample_behind(
        &self,
        graph_sample_index: usize,
        back_distance: f32,
        pos: Vec3,
    ) -> SpeederRaceRoadLineSample {
        let (mut edge_index, sample_index) =
            self.lookup.edge_and_sample_indices[graph_sample_index];
        let mut distance_along_edge =
            sample_index as f32 * self.edges[edge_index].spacing - back_distance;

        for _ in 0..self.route.max_edges {
            if distance_along_edge >= 0.0 {
                break;
            }

            let find_gap = |previous_edge_index: usize| {
                let edge = &self.edges[previous_edge_index];
                let behind_pos = edge
                    .sample_at((edge.len + distance_along_edge).max(0.0))
                    .pos;
                horizontal(behind_pos - pos).length_squared()
            };
            let Some(previous_edge_index) = self.incoming_edge_indices
                [self.edges[edge_index].from_point_index]
                .iter()
                .copied()
                .min_by(|&first, &second| find_gap(first).total_cmp(&find_gap(second)))
            else {
                break;
            };
            edge_index = previous_edge_index;
            distance_along_edge += self.edges[edge_index].len;
        }

        self.edges[edge_index].sample_at(distance_along_edge.max(0.0))
    }

    fn find_nearest_sample(
        &self,
        pos: Vec2,
        sample_set: &SpeederRaceGraphSampleSet,
    ) -> Option<usize> {
        let nearest_samples = sample_set.find_nearest_graph_sample_indices(pos);
        self.pick_nearest_sample(pos, nearest_samples.into_iter())
    }

    fn pick_nearest_sample(
        &self,
        pos: Vec2,
        graph_sample_indices: impl Iterator<Item = usize>,
    ) -> Option<usize> {
        graph_sample_indices
            .map(|graph_sample_index| {
                let sample = self.sample(graph_sample_index);
                let offset = sample.pos.xz() - pos;
                (offset.length_squared(), graph_sample_index)
            })
            .min_by(
                |(distance_squared1, graph_sample_index1),
                 (distance_squared2, graph_sample_index2)| {
                    distance_squared1
                        .total_cmp(distance_squared2)
                        .then(graph_sample_index1.cmp(graph_sample_index2))
                },
            )
            .map(|(_, graph_sample_index)| graph_sample_index)
    }

    fn find_samples_in_reach<'a>(
        &'a self,
        pos: Vec2,
        sample_set: &'a SpeederRaceGraphSampleSet,
    ) -> impl Iterator<Item = usize> + 'a {
        sample_set
            .find_graph_sample_indices_within(pos, self.lookup.max_sample_reach)
            .into_iter()
            .filter(move |&graph_sample_index| {
                let (edge_index, _) = self.lookup.edge_and_sample_indices[graph_sample_index];
                let sample = self.sample(graph_sample_index);
                let reach = self.edges[edge_index].spacing + sample.half_width;
                (sample.pos.xz() - pos).length_squared() <= reach * reach
            })
    }
}

fn find_fork_edge(
    graph: &SpeederRaceRacingGraph,
    from_id: u32,
    to_id: u32,
    npc_name: &str,
) -> Option<SpeederRaceEdgeIndices> {
    let edge_indices = graph.edge_between(from_id, to_id);
    if edge_indices.is_none() {
        info!("{npc_name}'s fork {from_id} to {to_id} is not an edge of the racing graph");
    }
    edge_indices
}

#[derive(Clone, Debug)]
struct SpeederRaceRouteFork {
    edge_index: usize,
    weight: u32,
    lap_indices: Option<Vec<u64>>,
}

impl SpeederRaceRouteFork {
    pub fn is_chosen_on(&self, lap_index: u64) -> bool {
        self.weight > 0
            && self
                .lap_indices
                .as_ref()
                .is_none_or(|lap_indices| lap_indices.contains(&lap_index))
    }
}

struct SpeederRaceForks {
    forks_by_point_index: HashMap<usize, Vec<SpeederRaceRouteFork>>,
    detour_seconds_by_edge_index: HashMap<usize, f32>,
}

fn index_forks(
    graph: &SpeederRaceRacingGraph,
    forks: &[SpeederRaceNpcFork],
    lap_count: u32,
    npc_name: &str,
) -> SpeederRaceForks {
    let mut forks_by_point_index: HashMap<usize, Vec<SpeederRaceRouteFork>> = HashMap::new();
    let mut detour_seconds_by_edge_index = HashMap::new();

    for fork in forks {
        let Some(edge) = find_fork_edge(graph, fork.from, fork.to, npc_name) else {
            continue;
        };
        forks_by_point_index
            .entry(edge.from_point_index)
            .or_default()
            .push(SpeederRaceRouteFork {
                edge_index: edge.edge_index,
                weight: fork.weight,
                lap_indices: fork.laps.as_ref().map(|laps| {
                    laps.iter()
                        .map(|&lap| u64::from(lap.saturating_sub(1)))
                        .collect()
                }),
            });
        if fork.detour_millis > 0 {
            detour_seconds_by_edge_index.insert(
                edge.edge_index,
                Duration::from_millis(fork.detour_millis.into()).as_secs_f32(),
            );
        }
    }

    for (&point_index, point_forks) in &forks_by_point_index {
        for lap_index in 0..u64::from(lap_count) {
            if !point_forks.iter().any(|fork| fork.is_chosen_on(lap_index)) {
                let point_id = graph
                    .point_indices
                    .iter()
                    .find_map(|(&id, &index)| (index == point_index).then_some(id));
                info!(
                    "{npc_name} has no fork from {point_id:?} on lap {}, so it takes any road there",
                    lap_index + 1
                );
            }
        }
    }

    SpeederRaceForks {
        forks_by_point_index,
        detour_seconds_by_edge_index,
    }
}

#[derive(Debug)]
struct SpeederRaceLoopDistances {
    // Meters by the shortest road, or infinity if no road connects the two points
    from_start: Vec<f32>,
    to_start: Vec<f32>,
}

impl SpeederRaceLoopDistances {
    pub fn is_on_loop(&self, point_index: usize) -> bool {
        self.from_start[point_index].is_finite()
    }
}

// Dijkstra's algorithm
fn shortest_distances<I: Iterator<Item = (usize, f32)>>(
    point_count: usize,
    source_point_index: usize,
    neighbors_of: impl Fn(usize) -> I,
) -> Vec<f32> {
    let mut distances = vec![f32::INFINITY; point_count];
    distances[source_point_index] = 0.0;
    // Distances are never negative, so their bits sort in the same order as they do
    let mut queue = BinaryHeap::from([Reverse((0.0f32.to_bits(), source_point_index))]);

    while let Some(Reverse((distance_bits, point_index))) = queue.pop() {
        let distance = f32::from_bits(distance_bits);
        if distance > distances[point_index] {
            continue;
        }
        for (next_point_index, len) in neighbors_of(point_index) {
            let distance_via_point = distance + len;
            if distance_via_point < distances[next_point_index] {
                distances[next_point_index] = distance_via_point;
                queue.push(Reverse((distance_via_point.to_bits(), next_point_index)));
            }
        }
    }

    distances
}

fn find_loop_distances(
    edges: &[SpeederRaceGraphEdge],
    incoming_edge_indices: &[Vec<usize>],
    outgoing_edge_indices: &[Vec<usize>],
    loop_start_point_index: usize,
) -> SpeederRaceLoopDistances {
    let point_count = outgoing_edge_indices.len();
    let from_start = shortest_distances(point_count, loop_start_point_index, |point_index| {
        outgoing_edge_indices[point_index]
            .iter()
            .map(|&edge_index| (edges[edge_index].to_point_index, edges[edge_index].len))
    });
    let to_start = shortest_distances(point_count, loop_start_point_index, |point_index| {
        incoming_edge_indices[point_index]
            .iter()
            .map(|&edge_index| (edges[edge_index].from_point_index, edges[edge_index].len))
    });

    SpeederRaceLoopDistances {
        from_start,
        to_start,
    }
}

fn add_pads_to_edges(
    edges: &mut [SpeederRaceGraphEdge],
    lookup: &SpeederRaceGraphSampleLookup,
    pads: &[SpeederRaceBoostPadDefinition],
    driver: &SpeederRaceNpcDriverConfig,
) {
    for pad in pads {
        let pos = Vec3::new(pad.pos.x, 0.0, pad.pos.z);

        let mut nearest_samples_by_edge_index: BTreeMap<usize, (f32, usize)> = BTreeMap::new();
        for graph_sample_index in lookup
            .all_samples
            .find_graph_sample_indices_within(pos.xz(), lookup.max_sample_reach + pad.radius)
        {
            let (edge_index, sample_index) = lookup.edge_and_sample_indices[graph_sample_index];
            let sample = &edges[edge_index].samples[sample_index];
            let distance_squared = horizontal(sample.pos - pos).length_squared();
            let nearest = nearest_samples_by_edge_index
                .entry(edge_index)
                .or_insert((distance_squared, sample_index));
            if distance_squared.total_cmp(&nearest.0).is_lt() {
                *nearest = (distance_squared, sample_index);
            }
        }

        for (edge_index, (_, sample_index)) in nearest_samples_by_edge_index {
            let edge = &mut edges[edge_index];
            let sample = edge.samples[sample_index];
            let sideways_offset = sample.find_sideways_offset(pos);

            // A pad beyond either end of this edge belongs to the neighboring edge. Placing it on
            // both edges would make NPCs touch it twice
            let distance_along_edge = edge.find_distance_along_edge(sample_index, pos);
            if !(0.0..=edge.len).contains(&distance_along_edge) {
                continue;
            }

            let is_off_road_height =
                (pad.pos.y - sample.pos.y).abs() > driver.pad_max_height_difference;
            let is_beside_road = sideways_offset.abs() > sample.half_width + pad.radius;
            if is_off_road_height || is_beside_road {
                continue;
            }

            edge.pads.push(SpeederRaceGraphEdgePad {
                distance_along_edge,
                sideways_offset,
                height: pad.pos.y,
                radius: pad.radius,
                slows_down: pad.slows_down,
            });
        }
    }
}

// Next gate index of each sample on each edge, or None off the loop
type SpeederRaceGraphSampleSegments = Vec<Vec<Option<usize>>>;

fn find_crossing_fraction(start: Vec2, end: Vec2, gate: &SpeederRaceGate) -> Option<f32> {
    if !segments_cross(start, end, gate.start, gate.end) {
        return None;
    }
    let (travel, line) = (end - start, gate.end - gate.start);
    Some(((gate.start - start).perp_dot(line) / travel.perp_dot(line)).clamp(0.0, 1.0))
}

// Follows the roads from each gate to the next. Returns None if gates are out of order or a road
// bypasses one
fn find_sample_segments(
    graph: &SpeederRaceRacingGraph,
    gates: &[SpeederRaceGate],
) -> Option<SpeederRaceGraphSampleSegments> {
    let crosses = |edge: &SpeederRaceGraphEdge, sample_index: usize, gate_index: usize| {
        let (from, to) = (
            &edge.samples[sample_index],
            &edge.samples[sample_index.saturating_add(1)],
        );
        let gate = &gates[gate_index];
        segments_cross(from.pos.xz(), to.pos.xz(), gate.start, gate.end)
    };
    let mut segments: SpeederRaceGraphSampleSegments = graph
        .edges
        .iter()
        .map(|edge| vec![None; edge.samples.len()])
        .collect();

    for segment_index in 0..gates.len() {
        let previous_gate_index = segment_index
            .checked_sub(1)
            .unwrap_or(gates.len().saturating_sub(1));
        let mut unvisited: Vec<(usize, usize)> = graph
            .edges
            .iter()
            .enumerate()
            .filter(|(_, edge)| graph.loop_distances.is_on_loop(edge.from_point_index))
            .flat_map(|(edge_index, edge)| {
                (0..edge.samples.len().saturating_sub(1))
                    .filter(|&sample_index| crosses(edge, sample_index, previous_gate_index))
                    .map(move |sample_index| (edge_index, sample_index.saturating_add(1)))
            })
            .collect();
        if unvisited.is_empty() {
            return None;
        }

        while let Some((edge_index, sample_index)) = unvisited.pop() {
            match segments[edge_index][sample_index].replace(segment_index) {
                Some(other_segment_index) if other_segment_index != segment_index => return None,
                Some(_) => continue,
                None => {}
            }

            let edge = &graph.edges[edge_index];
            if sample_index.saturating_add(1) == edge.samples.len() {
                unvisited.extend(
                    graph.outgoing_edge_indices[edge.to_point_index]
                        .iter()
                        .map(|&next_edge_index| (next_edge_index, 0)),
                );
            } else if !crosses(edge, sample_index, segment_index)
                && !crosses(edge, sample_index, previous_gate_index)
            {
                unvisited.push((edge_index, sample_index.saturating_add(1)));
            }
        }
    }

    let is_every_loop_sample_reached = graph
        .edges
        .iter()
        .zip(&segments)
        .filter(|(edge, _)| graph.loop_distances.is_on_loop(edge.from_point_index))
        .all(|(_, edge_segments)| edge_segments.iter().all(Option::is_some));
    is_every_loop_sample_reached.then_some(segments)
}

struct SpeederRaceLeastSquares {
    matrix: Vec<Vec<f64>>,
    targets: Vec<f64>,
}

impl SpeederRaceLeastSquares {
    pub fn new(free_count: usize) -> Self {
        SpeederRaceLeastSquares {
            matrix: vec![vec![0.0; free_count]; free_count],
            targets: vec![0.0; free_count],
        }
    }

    pub fn add(&mut self, terms: &[(usize, f64)], target: f64, weight: f64) {
        let free_count = self.targets.len();
        for &(row, row_factor) in terms.iter().filter(|(row, _)| *row < free_count) {
            self.targets[row] += weight * row_factor * target;
            for &(column, column_factor) in terms.iter().filter(|(column, _)| *column < free_count)
            {
                self.matrix[row][column] += weight * row_factor * column_factor;
            }
        }
    }

    pub fn solve(mut self) -> Vec<f64> {
        let free_count = self.targets.len();
        for (index, row) in self.matrix.iter_mut().enumerate() {
            // Prevents division by zero for unused variables
            row[index] += 1e-9;
        }
        for column in 0..free_count {
            let (upper_rows, lower_rows) = self.matrix.split_at_mut(column.saturating_add(1));
            let pivot_row = &upper_rows[column];
            for (row_offset, row) in lower_rows.iter_mut().enumerate() {
                let factor = row[column] / pivot_row[column];
                if factor == 0.0 {
                    continue;
                }
                for (value, pivot_value) in row.iter_mut().zip(pivot_row).skip(column) {
                    *value -= factor * pivot_value;
                }
                let target_index = column.saturating_add(1).saturating_add(row_offset);
                self.targets[target_index] -= factor * self.targets[column];
            }
        }

        let mut solution = vec![0.0; free_count.saturating_add(1)];
        for row in (0..free_count).rev() {
            let known: f64 = (row.saturating_add(1)..free_count)
                .map(|column| self.matrix[row][column] * solution[column])
                .sum();
            solution[row] = (self.targets[row] - known) / self.matrix[row][row];
        }
        solution
    }
}

// A progress value as two variables of the fit, each multiplied by a factor
type SpeederRaceFitTerms = [(usize, f64); 2];

// Part of an edge, split where gates cross it. Progress changes evenly along it
#[derive(Clone, Copy)]
struct SpeederRaceFitPiece {
    start_distance: f32,
    end_distance: f32,
    start_variable_index: usize,
    end_variable_index: usize,
}

impl SpeederRaceFitPiece {
    pub fn terms_at(&self, distance: f32) -> SpeederRaceFitTerms {
        let len = (self.end_distance - self.start_distance).max(f32::EPSILON);
        let fraction = f64::from(((distance - self.start_distance) / len).clamp(0.0, 1.0));
        [
            (self.start_variable_index, 1.0 - fraction),
            (self.end_variable_index, fraction),
        ]
    }
}

struct SpeederRaceProgressFit {
    sample_values: Vec<Vec<Option<f32>>>,
    gate_values: Vec<f32>,
    loop_start_value: f32,
}

// Chooses the progress at each graph point and gate. Ideally, each road gains progress equal to its
// length, and players next to each other on neighboring roads have equal progress. Roads between
// the same two points differ in length, so least squares finds a compromise
fn fit_progress(
    graph: &SpeederRaceRacingGraph,
    gates: &[SpeederRaceGate],
    segments: &SpeederRaceGraphSampleSegments,
) -> Option<SpeederRaceProgressFit> {
    let point_count = graph.outgoing_edge_indices.len();
    let finish_gate_index = gates.len().checked_sub(1)?;
    // The finish gate's variable is the progress of a whole lap. Just past it, progress is zero
    let gate_variable_index = |gate_index: usize| point_count.saturating_add(gate_index);
    // Progress just past the finish gate. It is past the values solved for, so it stays 0, which
    // leaves the other values one answer
    let zero_index = point_count.saturating_add(gates.len());
    let mut fit = SpeederRaceLeastSquares::new(zero_index);

    let mut sample_terms: Vec<Vec<Option<SpeederRaceFitTerms>>> = Vec::new();
    for (edge, edge_segments) in graph.edges.iter().zip(segments) {
        let mut pieces = Vec::new();
        let mut start = (0.0, edge.from_point_index);
        for (sample_index, pair) in edge_segments.windows(2).enumerate() {
            let (Some(segment_index), Some(next_segment_index)) = (pair[0], pair[1]) else {
                continue;
            };
            if segment_index == next_segment_index {
                continue;
            }
            let fraction = find_crossing_fraction(
                edge.samples[sample_index].pos.xz(),
                edge.samples[sample_index.saturating_add(1)].pos.xz(),
                &gates[segment_index],
            )?;
            let distance = (sample_index as f32 + fraction) * edge.spacing;
            pieces.push(SpeederRaceFitPiece {
                start_distance: start.0,
                end_distance: distance,
                start_variable_index: start.1,
                end_variable_index: gate_variable_index(segment_index),
            });
            start = match segment_index == finish_gate_index {
                true => (distance, zero_index),
                false => (distance, gate_variable_index(segment_index)),
            };
        }
        pieces.push(SpeederRaceFitPiece {
            start_distance: start.0,
            end_distance: edge.len,
            start_variable_index: start.1,
            end_variable_index: edge.to_point_index,
        });

        let is_on_loop = graph.loop_distances.is_on_loop(edge.from_point_index);
        if is_on_loop {
            for piece in &pieces {
                let len = piece.end_distance - piece.start_distance;
                fit.add(
                    &[
                        (piece.end_variable_index, 1.0),
                        (piece.start_variable_index, -1.0),
                    ],
                    f64::from(len),
                    f64::from(len.max(MIN_FIT_PIECE_LEN).recip()),
                );
            }
        }

        let mut piece_index = 0usize;
        sample_terms.push(
            (0..edge.samples.len())
                .map(|sample_index| {
                    let previous_segment_index = edge_segments[sample_index.saturating_sub(1)];
                    if edge_segments[sample_index] != previous_segment_index {
                        piece_index = piece_index.saturating_add(1);
                    }
                    let distance = sample_index as f32 * edge.spacing;
                    is_on_loop
                        .then(|| pieces.get(piece_index))
                        .flatten()
                        .map(|piece| piece.terms_at(distance))
                })
                .collect(),
        );
    }

    let all_samples = &graph.lookup.all_samples;
    for (graph_sample_index, &(edge_index, sample_index)) in
        graph.lookup.edge_and_sample_indices.iter().enumerate()
    {
        let Some(terms) = sample_terms[edge_index][sample_index] else {
            continue;
        };
        let sample = graph.sample(graph_sample_index);
        let nearby = all_samples
            .find_graph_sample_indices_within(sample.pos.xz(), graph.lookup.max_sample_reach);
        for other_index in nearby {
            let (other_edge_index, other_sample_index) =
                graph.lookup.edge_and_sample_indices[other_index];
            let Some(other_terms) = sample_terms[other_edge_index][other_sample_index] else {
                continue;
            };
            let other = graph.sample(other_index);
            let offset = other.pos - sample.pos;
            let distance_ahead = sample.find_offset_along_road(other.pos);
            let is_beside = other_index > graph_sample_index
                && other_edge_index != edge_index
                && segments[other_edge_index][other_sample_index]
                    == segments[edge_index][sample_index]
                && distance_ahead.abs() <= graph.edges[edge_index].spacing
                && horizontal(offset).length() <= sample.half_width + other.half_width
                && offset.y.abs() <= SAME_ROAD_LEVEL_MAX_HEIGHT_DIFFERENCE;
            if is_beside {
                let [(start_index, start_factor), (end_index, end_factor)] = terms;
                let difference = [
                    other_terms[0],
                    other_terms[1],
                    (start_index, -start_factor),
                    (end_index, -end_factor),
                ];
                fit.add(
                    &difference,
                    f64::from(distance_ahead),
                    SIDE_BY_SIDE_FIT_WEIGHT,
                );
            }
        }
    }

    let solution = fit.solve();
    let value_of = |terms: SpeederRaceFitTerms| -> f32 {
        terms
            .iter()
            .map(|&(variable_index, factor)| solution[variable_index] * factor)
            .sum::<f64>() as f32
    };
    Some(SpeederRaceProgressFit {
        sample_values: sample_terms
            .into_iter()
            .map(|edge_terms| {
                edge_terms
                    .into_iter()
                    .map(|terms| terms.map(value_of))
                    .collect()
            })
            .collect(),
        gate_values: (0..gates.len())
            .map(|gate_index| solution[gate_variable_index(gate_index)] as f32)
            .collect(),
        loop_start_value: solution[graph.loop_start_point_index] as f32,
    })
}

#[derive(Debug)]
struct SpeederRaceLapMetrics {
    lap_progress: f32,
    segment_start_progress: Vec<f32>,
    // Another part of the course can pass close by, such as a road above or alongside, so a
    // position is matched only against the road leading to the player's next gate
    segment_samples: Vec<SpeederRaceGraphSampleSet>,
    // Also holds the road from the start grid into the loop
    first_lap_first_segment_samples: SpeederRaceGraphSampleSet,
}

impl SpeederRaceLapMetrics {
    pub fn new(graph: &mut SpeederRaceRacingGraph, gates: &[SpeederRaceGate]) -> Option<Self> {
        let segments = find_sample_segments(graph, gates)?;
        // The road from the start grid counts as leading to the first gate
        let is_loop_start_before_first_gate = graph.outgoing_edge_indices
            [graph.loop_start_point_index]
            .iter()
            .all(|&edge_index| segments[edge_index][0] == Some(0));
        if !is_loop_start_before_first_gate {
            return None;
        }
        let fit = fit_progress(graph, gates, &segments)?;
        let lap_progress = *fit.gate_values.last()?;

        let mut is_lead_in_by_edge_index = Vec::new();
        for (edge_index, edge) in graph.edges.iter_mut().enumerate() {
            let distance_to_loop = graph.loop_distances.to_start[edge.to_point_index];
            let is_lead_in = !graph.loop_distances.is_on_loop(edge.from_point_index)
                && distance_to_loop.is_finite();
            is_lead_in_by_edge_index.push(is_lead_in);

            // Progress on the road into the loop counts back by distance from the loop's start
            let sample_progress: Vec<Option<(usize, f32)>> = (0..edge.samples.len())
                .map(|sample_index| match is_lead_in {
                    true => {
                        let distance_left =
                            distance_to_loop + edge.len - sample_index as f32 * edge.spacing;
                        Some((0, fit.loop_start_value - distance_left))
                    }
                    false => segments[edge_index][sample_index]
                        .zip(fit.sample_values[edge_index][sample_index]),
                })
                .collect();

            let mut progress_gains: Vec<f32> = sample_progress
                .windows(2)
                .map(|neighbors| match neighbors {
                    &[Some((segment_index, value)), Some((next_segment_index, next_value))] => {
                        let passes_finish = next_segment_index < segment_index;
                        next_value - value + if passes_finish { lap_progress } else { 0.0 }
                    }
                    _ => 0.0,
                })
                .collect();
            let is_gaining_too_slowly =
                sample_progress
                    .iter()
                    .zip(&progress_gains)
                    .any(|(progress, &gain)| {
                        progress.is_some() && gain < MIN_PROGRESS_PER_METER * edge.spacing
                    });
            if is_gaining_too_slowly {
                return None;
            }
            progress_gains.extend(progress_gains.last().copied());

            for ((sample, progress), change_per_sample) in edge
                .samples
                .iter_mut()
                .zip(sample_progress)
                .zip(progress_gains)
            {
                sample.progress =
                    progress.map(|(segment_index, value)| SpeederRaceGraphSampleProgress {
                        segment_index,
                        value,
                        change_per_sample,
                    });
            }
        }

        let samples_of = |segment_index: usize, with_lead_in: bool| {
            let graph = &*graph;
            let is_lead_in_by_edge_index = &is_lead_in_by_edge_index;
            SpeederRaceGraphSampleSet::new(
                graph
                    .lookup
                    .edge_and_sample_indices
                    .iter()
                    .enumerate()
                    .filter_map(move |(graph_sample_index, &(edge_index, _))| {
                        let sample = graph.sample(graph_sample_index);
                        let is_included = sample.progress?.segment_index == segment_index
                            && (with_lead_in || !is_lead_in_by_edge_index[edge_index]);
                        is_included.then_some((graph_sample_index, sample.pos))
                    }),
            )
        };
        let segment_samples = (0..gates.len())
            .map(|segment_index| samples_of(segment_index, false))
            .collect();
        let first_lap_first_segment_samples = samples_of(0, true);
        let segment_start_progress = iter::once(0.0)
            .chain(fit.gate_values.iter().copied())
            .take(gates.len())
            .collect();

        Some(SpeederRaceLapMetrics {
            lap_progress,
            segment_start_progress,
            segment_samples,
            first_lap_first_segment_samples,
        })
    }

    pub fn segment_index(&self, progress: &SpeederRaceProgress) -> usize {
        progress
            .next_gate_index
            .checked_rem(self.segment_start_progress.len())
            .unwrap_or(0)
    }

    pub fn samples_for(&self, progress: &SpeederRaceProgress) -> &SpeederRaceGraphSampleSet {
        match (progress.laps, self.segment_index(progress)) {
            (0, 0) => &self.first_lap_first_segment_samples,
            (_, segment_index) => &self.segment_samples[segment_index],
        }
    }

    pub fn race_progress(&self, progress: &SpeederRaceProgress, value: Option<f32>) -> f32 {
        // Without a progress value for the lap, the racer counts as being at the last gate it passed
        let value =
            value.unwrap_or_else(|| self.segment_start_progress[self.segment_index(progress)]);
        progress.laps as f32 * self.lap_progress + value
    }

    pub fn race_progress_on_route(
        &self,
        progress: &SpeederRaceProgress,
        route_progress: Option<SpeederRaceGraphSampleProgress>,
    ) -> f32 {
        let last_segment_index = self.segment_start_progress.len().saturating_sub(1);
        let value = route_progress.map(|route_progress| {
            match (route_progress.segment_index, self.segment_index(progress)) {
                // The NPC has crossed the finish gate, but its route has not
                (route_segment_index, 0) if route_segment_index == last_segment_index => {
                    route_progress.value - self.lap_progress
                }
                // The route has crossed the finish gate, but the NPC has not
                (0, segment_index) if segment_index == last_segment_index => {
                    route_progress.value + self.lap_progress
                }
                _ => route_progress.value,
            }
        });
        self.race_progress(progress, value)
    }
}

#[derive(Clone, Debug)]
pub struct SpeederRaceCourse {
    graph: Arc<SpeederRaceRacingGraph>,
    lap_metrics: Arc<SpeederRaceLapMetrics>,
}

impl SpeederRaceCourse {
    fn new(
        data: &SpeederRaceRacingGraphData,
        pads: &[SpeederRaceBoostPadDefinition],
        driver: &SpeederRaceNpcDriverConfig,
        gates: &[SpeederRaceGate],
    ) -> Option<Self> {
        let mut graph = SpeederRaceRacingGraph::new(data, pads, driver)?;
        let lap_metrics = Arc::new(SpeederRaceLapMetrics::new(&mut graph, gates)?);
        let graph = Arc::new(graph);
        SpeederRaceRoute::build_start_route(graph.clone(), &mut SmallRng::seed_from_u64(0))?;
        Some(SpeederRaceCourse { graph, lap_metrics })
    }
}

#[derive(Clone, Debug)]
struct SpeederRaceRoute {
    graph: Arc<SpeederRaceRacingGraph>,
    // Never empty once built: `build_start_route` returns a route only after adding an edge, and
    // the methods that remove edges always keep one, which `sample_at` relies on
    edges: VecDeque<SpeederRaceRouteEdge>,
    end_distance: f32,
    forks_by_point_index: HashMap<usize, Vec<SpeederRaceRouteFork>>,
    detour_seconds_by_edge_index: HashMap<usize, f32>,
    fork_seed: Option<u64>,
    leader_edge_indices: Vec<usize>,
}

#[derive(Clone, Copy, Debug)]
struct SpeederRaceRouteEdge {
    graph_edge_index: usize,
    start_distance: f32,
    lap_index: u64,
}

impl SpeederRaceRoute {
    pub fn build_start_route(
        graph: Arc<SpeederRaceRacingGraph>,
        rng: &mut impl Rng,
    ) -> Option<Self> {
        let mut route = SpeederRaceRoute {
            graph,
            edges: VecDeque::new(),
            end_distance: 0.0,
            forks_by_point_index: HashMap::new(),
            detour_seconds_by_edge_index: HashMap::new(),
            fork_seed: None,
            leader_edge_indices: Vec::new(),
        };

        let mut point_index = route.graph.start_grid_point_index;
        for _ in 0..route.graph.route.max_edges {
            if point_index == route.graph.loop_start_point_index && !route.edges.is_empty() {
                return Some(route);
            }
            let edge_index = route.pick_edge(point_index, rng, true)?;
            route.push_edge(edge_index);
            point_index = route.graph.edges[edge_index].to_point_index;
        }

        None
    }

    pub fn graph_edge_at(&self, distance: f32) -> Option<usize> {
        self.entry_index_at(distance)
            .map(|entry_index| self.edges[entry_index].graph_edge_index)
    }

    pub fn extend_until(&mut self, target_end_distance: f32, rng: &mut impl Rng) {
        let mut added_edge_count = 0;

        while self.end_distance < target_end_distance
            && added_edge_count < self.graph.route.max_edges
        {
            added_edge_count = added_edge_count.saturating_add(1);
            let Some(last_route_edge) = self.edges.back() else {
                return;
            };
            let point_index = self.graph.edges[last_route_edge.graph_edge_index].to_point_index;
            match self.pick_edge(point_index, rng, false) {
                Some(edge_index) => self.push_edge(edge_index),
                None => return,
            }
        }
    }

    pub fn divert_to_road_under(
        &mut self,
        pos: Vec3,
        distance: f32,
        driver: &SpeederRaceNpcDriverConfig,
    ) -> bool {
        if self.sample_at(distance).is_within_width(pos) {
            return false;
        }

        let Some(SpeederRaceEdgePosition {
            edge_index,
            distance_along_edge,
        }) = self
            .graph
            .road_under(pos, driver.free_body_road_max_height_difference)
        else {
            return false;
        };

        if self.graph_edge_at(distance) == Some(edge_index) {
            return false;
        }

        self.restart_on_edge(edge_index, distance, distance_along_edge);
        true
    }

    pub fn drop_from_closed_road(
        &mut self,
        pos: Vec3,
        distance: f32,
        closed_edge_indices: &[usize],
    ) -> bool {
        let is_on_closed_road = self
            .graph_edge_at(distance)
            .is_some_and(|edge_index| closed_edge_indices.contains(&edge_index));
        if !is_on_closed_road {
            return false;
        }

        let Some(SpeederRaceEdgePosition {
            edge_index,
            distance_along_edge,
        }) = self.graph.highest_open_road_below(pos, closed_edge_indices)
        else {
            return false;
        };

        self.restart_on_edge(edge_index, distance, distance_along_edge);
        true
    }

    fn restart_on_edge(&mut self, edge_index: usize, distance: f32, distance_along_edge: f32) {
        let current_route_edge = self.edges.get(self.entry_index_at(distance).unwrap_or(0));
        let lap_index = self.find_lap_index(current_route_edge, edge_index);
        self.edges.clear();
        self.end_distance = distance - distance_along_edge;
        self.push_edge_on_lap(edge_index, lap_index);
    }

    pub fn trim_before(&mut self, start_distance: f32) {
        while self.edges.len() > 1 && self.edges[1].start_distance <= start_distance {
            self.edges.pop_front();
        }
    }

    pub fn sample_at(&self, distance: f32) -> SpeederRaceRoadLineSample {
        let (graph_edge, distance_along_edge) = self.edge_and_distance_along_edge(distance);
        graph_edge.sample_at(distance_along_edge)
    }

    pub fn find_nearest_distance(&self, pos: Vec3) -> f32 {
        self.find_nearest_distance_between(pos, 0.0, self.end_distance, horizontal)
    }

    pub fn find_nearest_distance_near(
        &self,
        pos: Vec3,
        expected_distance: f32,
        search_radius: f32,
        driver: &SpeederRaceNpcDriverConfig,
    ) -> f32 {
        let route_start = self
            .edges
            .front()
            .map_or(0.0, |route_edge| route_edge.start_distance);
        let min_distance =
            (expected_distance - search_radius - driver.free_body_search_behind).max(route_start);
        let max_distance = (expected_distance + search_radius + driver.free_body_search_ahead)
            .min(self.end_distance);
        self.find_nearest_distance_between(pos, min_distance, max_distance, identity)
    }

    pub fn pads_between(
        &self,
        from_distance: f32,
        to_distance: f32,
    ) -> impl Iterator<Item = (f32, &SpeederRaceGraphEdgePad)> + '_ {
        self.edges
            .range(
                self.edges
                    .partition_point(|route_edge| route_edge.start_distance < from_distance)
                    .saturating_sub(1)..,
            )
            .take_while(move |route_edge| route_edge.start_distance <= to_distance)
            .filter_map(move |route_edge| {
                let edge_start_distance = route_edge.start_distance;
                let edge = &self.graph.edges[route_edge.graph_edge_index];
                (edge_start_distance + edge.len >= from_distance)
                    .then_some((edge, edge_start_distance))
            })
            .flat_map(move |(edge, edge_start_distance)| {
                edge.pads
                    .iter()
                    .map(move |pad| (edge_start_distance + pad.distance_along_edge, pad))
                    .filter(move |(distance, _)| {
                        *distance > from_distance && *distance <= to_distance
                    })
            })
    }

    pub fn speed_limit(
        &self,
        distance: f32,
        driver: &SpeederRaceNpcDriverConfig,
        current_speed: f32,
    ) -> f32 {
        let mut speed_limit_squared = f32::INFINITY;
        let mut look_ahead_distance = 0.0;

        let max_look_ahead_distance = (current_speed
            * Duration::from_millis(driver.speed_limit_look_millis.into()).as_secs_f32())
        .max(driver.speed_limit_min_look_ahead)
        .min(self.graph.route.ahead);

        while look_ahead_distance <= max_look_ahead_distance {
            let curvature = self.sample_at(distance + look_ahead_distance).curvature;
            let corner_speed_squared =
                driver.max_lateral_acceleration / curvature.abs().max(f32::EPSILON);
            let braking_speed_squared =
                corner_speed_squared + 2.0 * driver.braking * look_ahead_distance;
            speed_limit_squared = speed_limit_squared.min(braking_speed_squared);
            look_ahead_distance += self.graph.route.speed_limit_step;
        }

        speed_limit_squared.sqrt()
    }

    fn push_edge(&mut self, edge_index: usize) {
        let lap_index = self.find_lap_index(self.edges.back(), edge_index);
        self.push_edge_on_lap(edge_index, lap_index);
    }

    fn push_edge_on_lap(&mut self, edge_index: usize, lap_index: u64) {
        self.edges.push_back(SpeederRaceRouteEdge {
            graph_edge_index: edge_index,
            start_distance: self.end_distance,
            lap_index,
        });
        self.end_distance += self.graph.edges[edge_index].len;
    }

    // Finds the lap of a road joining the route. Roads are planned well ahead, so the NPC's own lap
    // can't be used
    fn find_lap_index(
        &self,
        previous_route_edge: Option<&SpeederRaceRouteEdge>,
        edge_index: usize,
    ) -> u64 {
        let Some(previous_route_edge) = previous_route_edge else {
            return 0;
        };
        // Negative on road leading into the loop
        let start_loop_distance = |edge_index: usize| {
            let point_index = self.graph.edges[edge_index].from_point_index;
            let distances = &self.graph.loop_distances;
            match distances.from_start[point_index].is_finite() {
                true => distances.from_start[point_index],
                false => -distances.to_start[point_index],
            }
        };
        let lap_index = previous_route_edge.lap_index;
        let (previous_distance, distance) = (
            start_loop_distance(previous_route_edge.graph_edge_index),
            start_loop_distance(edge_index),
        );
        if !previous_distance.is_finite() || !distance.is_finite() {
            return lap_index;
        }
        // A jump of over half a loop means the loop's start lies between the two
        let half_loop_len = self.graph.loop_len / 2.0;
        if distance < previous_distance - half_loop_len {
            lap_index.saturating_add(1)
        } else if distance > previous_distance + half_loop_len {
            // A knock moved the NPC back across the start. Without going back a lap here, passing
            // the start again would leave its route a lap ahead
            lap_index.saturating_sub(1)
        } else {
            lap_index
        }
    }

    fn pick_edge(
        &mut self,
        point_index: usize,
        rng: &mut impl Rng,
        toward_loop: bool,
    ) -> Option<usize> {
        let lap_index = self.graph.outgoing_edge_indices[point_index]
            .first()
            .map_or(0, |&edge_index| {
                self.find_lap_index(self.edges.back(), edge_index)
            });
        if let Some(fork_edge_index) = self.pick_fork_edge(point_index, lap_index, rng) {
            return Some(fork_edge_index);
        }

        let outgoing_edge_indices = &self.graph.outgoing_edge_indices[point_index];
        let loop_leading_edge_indices: Vec<usize> = outgoing_edge_indices
            .iter()
            .copied()
            .filter(|edge_index| {
                !toward_loop
                    || self.graph.loop_distances.to_start
                        [self.graph.edges[*edge_index].to_point_index]
                        .is_finite()
            })
            .collect();
        let candidate_edge_indices = if loop_leading_edge_indices.is_empty() {
            outgoing_edge_indices
        } else {
            &loop_leading_edge_indices
        };

        candidate_edge_indices.choose(rng).copied()
    }

    fn pick_fork_edge(
        &self,
        point_index: usize,
        lap_index: u64,
        rng: &mut impl Rng,
    ) -> Option<usize> {
        let forks: Vec<&SpeederRaceRouteFork> = self
            .forks_by_point_index
            .get(&point_index)?
            .iter()
            .filter(|fork| fork.is_chosen_on(lap_index))
            .collect();

        if let Some(leader_fork) = forks
            .iter()
            .find(|fork| self.leader_edge_indices.contains(&fork.edge_index))
        {
            return Some(leader_fork.edge_index);
        }

        let total_weight: u32 = forks.iter().map(|fork| fork.weight).sum();
        if total_weight == 0 {
            return None;
        }
        let mut roll = match self.fork_seed {
            Some(seed) => SmallRng::seed_from_u64(seed ^ ((point_index as u64) << 40) ^ lap_index)
                .gen_range(0..total_weight),
            None => rng.gen_range(0..total_weight),
        };
        forks.iter().find_map(|fork| match roll < fork.weight {
            true => Some(fork.edge_index),
            false => {
                roll -= fork.weight;
                None
            }
        })
    }

    fn entry_index_at(&self, distance: f32) -> Option<usize> {
        self.edges
            .partition_point(|route_edge| route_edge.start_distance <= distance)
            .checked_sub(1)
    }

    fn edge_and_distance_along_edge(&self, distance: f32) -> (&SpeederRaceGraphEdge, f32) {
        let route_edge = self.edges[self.entry_index_at(distance).unwrap_or(0)];
        (
            &self.graph.edges[route_edge.graph_edge_index],
            distance - route_edge.start_distance,
        )
    }

    fn find_nearest_distance_between(
        &self,
        pos: Vec3,
        min_distance: f32,
        max_distance: f32,
        to_measured_space: fn(Vec3) -> Vec3,
    ) -> f32 {
        let first_entry_index = self.entry_index_at(min_distance).unwrap_or(0);
        let pos = to_measured_space(pos);
        self.edges
            .range(first_entry_index..)
            .take_while(|route_edge| route_edge.start_distance <= max_distance)
            .flat_map(|route_edge| {
                let edge = &self.graph.edges[route_edge.graph_edge_index];
                let sample_index_at =
                    |distance: f32| (distance - route_edge.start_distance) / edge.spacing;
                let first_sample_index = sample_index_at(min_distance).floor().max(0.0) as usize;
                let last_sample_index = (sample_index_at(max_distance).ceil().max(0.0) as usize)
                    .min(edge.samples.len().saturating_sub(1))
                    .max(first_sample_index.saturating_add(1));
                (first_sample_index..last_sample_index).filter_map(move |sample_index| {
                    let from = to_measured_space(edge.samples.get(sample_index)?.pos);
                    let to =
                        to_measured_space(edge.samples.get(sample_index.saturating_add(1))?.pos);
                    let closest = find_closest_on_segment(pos, from, to);
                    let fraction = closest.distance(from) / from.distance(to).max(f32::EPSILON);
                    let distance =
                        route_edge.start_distance + (sample_index as f32 + fraction) * edge.spacing;
                    Some((closest.distance_squared(pos), distance))
                })
            })
            .min_by(|(first_gap, _), (second_gap, _)| first_gap.total_cmp(second_gap))
            .map_or(min_distance, |(_, distance)| {
                distance.min(max_distance).max(min_distance)
            })
    }
}

#[derive(Clone, Debug, Default)]
struct SpeederRaceBoost {
    chain_step: u32,
    remaining_seconds: f32,
    speed_cap_factor: f32,
    boost_acceleration: f32,
    is_super_boost: bool,
    pending_pad_pulse: bool,
    last_pad_slows_down: bool,
}

impl SpeederRaceBoost {
    pub fn tick(&mut self) {
        self.remaining_seconds = (self.remaining_seconds - PHYSICS_STEP_SECONDS).max(0.0);
        if !self.is_pad_effect_running() {
            self.speed_cap_factor = 0.0;
            self.boost_acceleration = 0.0;
            self.is_super_boost = false;
        }
    }

    pub fn speed_factor(&self) -> f32 {
        match self.is_pad_effect_running() {
            true => self.speed_cap_factor,
            false => 1.0,
        }
    }

    pub fn is_pad_effect_running(&self) -> bool {
        self.remaining_seconds > 0.0
    }

    pub fn touch_pad(
        &mut self,
        physics: &SpeederRacePhysicsConfig,
        rules: &SpeederRaceRulesConfig,
        slows_down: bool,
    ) {
        let (pad_type, next_chain_step) = match slows_down {
            true => (rules.slowdown_pad_type, self.chain_step),
            false => (rules.boost_pad_type, self.chain_step.saturating_add(1)),
        };
        let find_preset = |chain_step| {
            physics
                .boost_presets
                .iter()
                .find(|preset| preset.pad_type == pad_type && preset.chain_step == chain_step)
                .map(|preset| (chain_step, preset))
        };
        // A step without a preset, such as one past the last, starts the chain over
        let Some((chain_step, preset)) = find_preset(next_chain_step).or_else(|| find_preset(1))
        else {
            return;
        };

        self.chain_step = chain_step;
        self.pending_pad_pulse = true;
        self.last_pad_slows_down = slows_down;
        if self.is_super_boost && !preset.super_boost {
            return;
        }

        // Presets have the same values at a pad's center and edge
        let speed_cap_factor = preset.speed_cap_center_kmh / physics.top_speed_kmh;
        if preset.override_speed_cap || speed_cap_factor > self.speed_cap_factor {
            self.speed_cap_factor = speed_cap_factor;
        }
        self.remaining_seconds = self.remaining_seconds.max(preset.duration_center_seconds);
        self.boost_acceleration = self
            .boost_acceleration
            .max(preset.force_center / physics.mass);
        self.is_super_boost = preset.super_boost;
    }
}

#[derive(Clone, Copy, Debug)]
struct SpeederRaceHull {
    center: Vec2,
    forward: Vec2,
    half_len: f32,
    half_width: f32,
}

impl SpeederRaceHull {
    pub fn new(config: &SpeederRaceHitConfig, origin: Vec2, facing: Vec2) -> Self {
        let facing = facing.try_normalize().unwrap_or(Vec2::Y);
        SpeederRaceHull {
            center: origin + facing * config.hull_center_offset,
            forward: facing,
            half_len: config.hull_len / 2.0,
            half_width: config.hull_width / 2.0,
        }
    }

    pub fn right(&self) -> Vec2 {
        self.forward.perp()
    }

    pub fn corners(&self) -> [Vec2; 4] {
        let to_front = self.forward * self.half_len;
        let to_right = self.right() * self.half_width;
        [
            self.center - to_front - to_right,
            self.center + to_front - to_right,
            self.center + to_front + to_right,
            self.center - to_front + to_right,
        ]
    }

    pub fn faces(&self) -> [SpeederRaceHullFace; 4] {
        let half_len_with_margin = self.half_len + HULL_MARGIN;
        let half_width_with_margin = self.half_width + HULL_MARGIN;
        let hull_right = self.right();
        [
            SpeederRaceHullFace {
                normal: self.forward,
                center: self.center + self.forward * half_len_with_margin,
                tangent: hull_right,
                half_span: half_width_with_margin,
            },
            SpeederRaceHullFace {
                normal: -self.forward,
                center: self.center - self.forward * half_len_with_margin,
                tangent: hull_right,
                half_span: half_width_with_margin,
            },
            SpeederRaceHullFace {
                normal: hull_right,
                center: self.center + hull_right * half_width_with_margin,
                tangent: self.forward,
                half_span: half_len_with_margin,
            },
            SpeederRaceHullFace {
                normal: -hull_right,
                center: self.center - hull_right * half_width_with_margin,
                tangent: self.forward,
                half_span: half_len_with_margin,
            },
        ]
    }

    pub fn half_extent_along(&self, axis: Vec2) -> f32 {
        (self.half_len + HULL_MARGIN) * self.forward.dot(axis).abs()
            + (self.half_width + HULL_MARGIN) * self.right().dot(axis).abs()
    }

    pub fn may_overlap(&self, other: &SpeederRaceHull) -> bool {
        let radius_sum = self.bounding_radius() + other.bounding_radius();
        self.center.distance_squared(other.center) <= radius_sum * radius_sum
    }

    fn bounding_radius(&self) -> f32 {
        self.half_len + self.half_width + 2.0 * HULL_MARGIN
    }
}

#[derive(Clone, Copy, Debug)]
struct SpeederRaceHullFace {
    normal: Vec2,
    center: Vec2,
    tangent: Vec2,
    half_span: f32,
}

#[derive(Clone, Copy, Debug)]
struct SpeederRaceHullContact {
    normal: Vec2,
    penetration: f32,
    point: Vec2,
}

// The axis along which two hulls overlap least. Finding the contact point is more expensive, so
// callers that only want overlapping hulls check this first
#[derive(Clone, Copy, Debug)]
struct SpeederRaceHullOverlap {
    normal: Vec2,
    penetration: f32,
    is_first_hull_axis: bool,
}

impl SpeederRaceHullOverlap {
    pub fn new(hull1: &SpeederRaceHull, hull2: &SpeederRaceHull) -> Self {
        let center_difference = hull1.center - hull2.center;
        let axes = [hull1.forward, hull1.right(), hull2.forward, hull2.right()];

        let mut overlap = SpeederRaceHullOverlap {
            normal: hull1.forward,
            penetration: f32::MAX,
            is_first_hull_axis: true,
        };
        for (axis_index, axis) in axes.into_iter().enumerate() {
            let center_offset_along_axis = center_difference.dot(axis);
            let penetration = hull1.half_extent_along(axis) + hull2.half_extent_along(axis)
                - center_offset_along_axis.abs();
            if penetration < overlap.penetration {
                overlap.penetration = penetration;
                overlap.normal = axis * center_offset_along_axis.signum();
                overlap.is_first_hull_axis = axis_index < 2;
            }
        }

        overlap
    }

    pub fn contact(
        self,
        hull1: &SpeederRaceHull,
        hull2: &SpeederRaceHull,
    ) -> SpeederRaceHullContact {
        let manifold = match self.is_first_hull_axis {
            true => manifold_point(hull1, hull2, -self.normal),
            false => manifold_point(hull2, hull1, self.normal),
        };

        SpeederRaceHullContact {
            normal: self.normal,
            penetration: self.penetration,
            point: manifold.unwrap_or_else(|| contact_point(&hull1.corners(), &hull2.corners())),
        }
    }
}

fn hull_contact(hull1: &SpeederRaceHull, hull2: &SpeederRaceHull) -> SpeederRaceHullContact {
    SpeederRaceHullOverlap::new(hull1, hull2).contact(hull1, hull2)
}

// Cuts the side of the clipped hull that faces the clipping hull to the span of the clipping
// hull's facing side. Returns the middle of what is left inside, or None if nothing is
fn manifold_point(
    clipping_hull: &SpeederRaceHull,
    clipped_hull: &SpeederRaceHull,
    outward: Vec2,
) -> Option<Vec2> {
    let alignment = |clipping_face: &SpeederRaceHullFace| clipping_face.normal.dot(outward);
    let clipping_face = clipping_hull
        .faces()
        .into_iter()
        .max_by(|first_face, second_face| {
            alignment(first_face).total_cmp(&alignment(second_face))
        })?;
    let clipped_face = clipped_hull
        .faces()
        .into_iter()
        .min_by(|first_face, second_face| {
            alignment(first_face).total_cmp(&alignment(second_face))
        })?;

    let clipped_ends = [
        clipped_face.center - clipped_face.tangent * clipped_face.half_span,
        clipped_face.center + clipped_face.tangent * clipped_face.half_span,
    ];
    let offset_along_face = |point: Vec2| (point - clipping_face.center).dot(clipping_face.tangent);
    let (start_offset, end_offset) = (
        offset_along_face(clipped_ends[0]),
        offset_along_face(clipped_ends[1]),
    );
    let offset_change = end_offset - start_offset;
    let (first_fraction, last_fraction) = match offset_change.abs() > f32::EPSILON {
        true => {
            let crossing_fractions = [
                (-clipping_face.half_span - start_offset) / offset_change,
                (clipping_face.half_span - start_offset) / offset_change,
            ];
            (
                crossing_fractions[0].min(crossing_fractions[1]).max(0.0),
                crossing_fractions[0].max(crossing_fractions[1]).min(1.0),
            )
        }
        false if start_offset.abs() <= clipping_face.half_span => (0.0, 1.0),
        false => return None,
    };
    if first_fraction > last_fraction {
        return None;
    }

    let distance_outside_face =
        |point: Vec2| (point - clipping_face.center).dot(clipping_face.normal);
    let points_inside: Vec<Vec2> = [first_fraction, last_fraction]
        .into_iter()
        .map(|fraction| clipped_ends[0].lerp(clipped_ends[1], fraction))
        .filter_map(|point| {
            let point_distance_outside = distance_outside_face(point);
            (point_distance_outside <= 0.0)
                .then(|| point - clipping_face.normal * point_distance_outside / 2.0)
        })
        .collect();
    (!points_inside.is_empty())
        .then(|| points_inside.iter().sum::<Vec2>() / points_inside.len() as f32)
}

fn contact_point(corners1: &[Vec2; 4], corners2: &[Vec2; 4]) -> Vec2 {
    let mut corner_to_side_gaps = Vec::with_capacity(32);
    for (corners, other_corners) in [(corners1, corners2), (corners2, corners1)] {
        let sides = other_corners
            .iter()
            .zip(other_corners.iter().cycle().skip(1));
        for corner in corners {
            for (side_start, side_end) in sides.clone() {
                let closest_point = find_closest_on_segment(
                    corner.extend(0.0),
                    side_start.extend(0.0),
                    side_end.extend(0.0),
                )
                .truncate();
                corner_to_side_gaps.push((
                    corner.distance(closest_point),
                    corner.midpoint(closest_point),
                ));
            }
        }
    }

    let least_distance = corner_to_side_gaps
        .iter()
        .map(|(distance, _)| *distance)
        .fold(f32::MAX, f32::min);
    let nearest_midpoints: Vec<Vec2> = corner_to_side_gaps
        .iter()
        .filter(|(distance, _)| *distance <= least_distance + CONTACT_POINT_TOLERANCE)
        .map(|(_, midpoint)| *midpoint)
        .collect();

    nearest_midpoints.iter().sum::<Vec2>() / nearest_midpoints.len() as f32
}

fn find_closest_on_segment(point: Vec3, start: Vec3, end: Vec3) -> Vec3 {
    let segment = end - start;
    let length_squared = segment.length_squared();
    if length_squared <= 0.0 {
        return start;
    }

    start + segment * ((point - start).dot(segment) / length_squared).clamp(0.0, 1.0)
}

fn contact_inverse_turn_mass(contact: &SpeederRaceHullContact, origin: Vec2, inertia: f32) -> f32 {
    let lever_arm = (contact.point - origin).perp_dot(contact.normal);
    lever_arm * lever_arm / inertia
}

fn contact_impulse(penetration: f32, separating_speed: f32, effective_mass: f32) -> f32 {
    let separation = penetration * CONTACT_ERROR_REDUCTION / PHYSICS_STEP_SECONDS;
    ((separation - separating_speed) / effective_mass).max(0.0)
}

fn point_speed(speed: Vec2, angular_speed: f32, arm: Vec2) -> Vec2 {
    speed + Vec2::new(angular_speed * arm.y, -angular_speed * arm.x)
}

fn ground_below(
    track: &Bvh,
    pos: Vec2,
    height: f32,
    driver: &SpeederRaceNpcDriverConfig,
) -> Option<f32> {
    let probe_top = height + driver.ground_probe_up;
    // A ray down the edge between two triangles can miss both, so a ray that misses is retried
    // slightly to the side
    NPC_GROUND_PROBE_OFFSETS.iter().find_map(|offset| {
        let probe_pos = pos + *offset;
        track
            .first_hit(
                [probe_pos.x, probe_top, probe_pos.y],
                [
                    probe_pos.x,
                    probe_top - driver.ground_probe_depth,
                    probe_pos.y,
                ],
            )
            .map(|hit| probe_top - hit.distance)
    })
}

fn average_ground_under_hull(
    track: &Bvh,
    pos: Vec2,
    yaw_radians: f32,
    height: f32,
    half_len: f32,
    driver: &SpeederRaceNpcDriverConfig,
) -> Option<f32> {
    let middle_height = ground_below(track, pos, height, driver)?;
    let to_front = horizontal_forward_from_yaw(yaw_radians) * half_len;
    let (total_height, height_count) = [-to_front, to_front]
        .into_iter()
        .filter_map(|offset| ground_below(track, pos + offset, height, driver))
        .filter(|end_height| (end_height - middle_height).abs() < NPC_MIN_LEDGE_HEIGHT)
        .fold(
            (middle_height, 1.0),
            |(total_height, height_count), end_height| {
                (total_height + end_height, height_count + 1.0)
            },
        );

    Some(total_height / height_count)
}

#[derive(Clone, Copy, Debug)]
struct SpeederRaceWallPush {
    normal: Vec2,
    depth: f32,
}

fn wall_correction(
    track: &Bvh,
    hull_before: &SpeederRaceHull,
    hull_after: &SpeederRaceHull,
    height: f32,
    max_normal_y: f32,
) -> Option<SpeederRaceWallPush> {
    let mut deepest_correction: Option<SpeederRaceWallPush> = None;

    for (corner_before, corner_after) in hull_before.corners().into_iter().zip(hull_after.corners())
    {
        let Some(hit) = track.first_hit(
            [corner_before.x, height, corner_before.y],
            [corner_after.x, height, corner_after.y],
        ) else {
            continue;
        };
        if hit.normal[1].abs() >= max_normal_y {
            continue;
        }
        let Some(normal) = Vec2::new(hit.normal[0], hit.normal[2]).try_normalize() else {
            continue;
        };

        let hit_point =
            corner_before + (corner_after - corner_before).normalize_or_zero() * hit.distance;
        let depth = (hit_point - corner_after).dot(normal) + HULL_MARGIN;
        if deepest_correction.is_none_or(|deepest| depth > deepest.depth) {
            deepest_correction = Some(SpeederRaceWallPush { normal, depth });
        }
    }

    deepest_correction
}

// `wall_correction` only catches steep surfaces. This also pushes the hull back sideways when a
// corner moves under ground higher than the bottom of the hull, such as a ramp rising beside it
fn find_push_from_raised_ground(
    track: &Bvh,
    hull_before: &SpeederRaceHull,
    hull_after: &SpeederRaceHull,
    height: f32,
    driver: &SpeederRaceNpcDriverConfig,
) -> Option<SpeederRaceWallPush> {
    let is_under_ground = |corner: Vec2| {
        ground_below(track, corner, height, driver).is_some_and(|ground| ground > height)
    };

    hull_before
        .corners()
        .into_iter()
        .zip(hull_after.corners())
        .filter(|&(corner_before, corner_after)| {
            is_under_ground(corner_after) && !is_under_ground(corner_before)
        })
        .filter_map(|(corner_before, corner_after)| {
            let toward_center = (hull_after.center - corner_after).dot(hull_after.right());
            let normal = hull_after.right() * toward_center.signum();
            let sideways_distance = (corner_before - corner_after).dot(normal);
            (sideways_distance > 0.0).then_some(SpeederRaceWallPush {
                normal,
                depth: sideways_distance + HULL_MARGIN,
            })
        })
        .max_by(|first, second| first.depth.total_cmp(&second.depth))
}

#[derive(Clone, Copy, Debug)]
struct SpeederRaceFreeBody {
    pos: Vec2,
    speed: Vec2,
    yaw_radians: f32,
    angular_speed: f32,
    steering: f32,
}

impl SpeederRaceFreeBody {
    pub fn forward(&self) -> Vec2 {
        horizontal_forward_from_yaw(self.yaw_radians)
    }

    // Steers as a player does, by holding a steering key left or right or letting go. A key is
    // pressed for a large enough yaw error, and let go once the yaw will coast the rest of the way.
    pub fn steer_toward(
        &mut self,
        desired_yaw_radians: f32,
        press_error_radians: f32,
        ramp_rate: f32,
    ) {
        let coast_radians =
            self.angular_speed * PHYSICS_STEP_SECONDS * YAW_STEP_FACTOR / (1.0 - YAW_STEP_FACTOR);
        let error_radians = normalize_angle(desired_yaw_radians - self.yaw_radians - coast_radians);
        let is_still_held = self.steering * error_radians > 0.0;
        if !is_still_held && error_radians.abs() <= press_error_radians {
            self.steering = 0.0;
            return;
        }

        // Client ramps a held key up from center, even when it was just held the other way
        let key = error_radians.signum();
        let ramped = (self.steering * key).max(0.0) + ramp_rate * PHYSICS_STEP_SECONDS;
        self.steering = key * ramped.min(1.0);
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum SpeederRaceRacerRef {
    Npc(usize),
    Player(usize),
}

#[derive(Clone, Debug, Default)]
struct SpeederRaceStandings {
    race_progresses: Vec<f32>,
    places: Vec<u32>,
}

#[derive(Clone, Copy, Debug)]
struct SpeederRaceFollowCandidate {
    npc_pace: Option<f32>,
    race_progress: f32,
    pos: Vec2,
    speed: f32,
    finished: bool,
}

impl SpeederRaceFollowCandidate {
    // Race progress is not a distance, so it only rules out racers that are close by on another
    // lap or another part of the course. Gaps are measured between positions
    pub fn is_near_in_race(&self, driver: &SpeederRaceNpcDriverConfig, own_progress: f32) -> bool {
        (self.race_progress - own_progress).abs() <= driver.follow_distance
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct SpeederRaceRidePartner {
    player_index: usize,
    target_speed: f32,
}

#[derive(Clone, Copy, Debug)]
struct SpeederRaceLaneShift {
    ranking_gap: f32,
    offset_change: f32,
}

#[derive(Clone, Copy, Debug)]
struct SpeederRaceLeader {
    candidate_index: usize,
    gap_ahead: f32,
    speed: f32,
}

#[derive(Clone, Debug)]
struct SpeederRaceNpcRacer {
    guid: u64,
    name: String,
    name_id: i32,
    config_index: usize,
    start_grid_slot_index: usize,
    pace: f32,
    route: SpeederRaceRoute,
    route_distance: f32,
    line_offset: f32,
    lateral_speed: f32,
    start_line_offset: f32,
    start_route_distance: f32,
    pos: Vec3,
    yaw_radians: f32,
    line_yaw_radians: f32,
    angular_speed: f32,
    pitch_radians: f32,
    free_body: Option<SpeederRaceFreeBody>,
    rider_reset: Option<MinigameCountdown>,
    last_player_hit: Option<MinigameStopwatch>,
    last_speed: Vec2,
    forward_speed: f32,
    steering: f32,
    is_throttle_pressed: bool,
    throttle_level: f32,
    is_brake_pressed: bool,
    speed: Vec3,
    flight_vertical_speed: Option<f32>,
    last_target_height: Option<f32>,
    ground_height: f32,
    rng: SmallRng,
    avoidance_offset: Option<f32>,
    ride_alongside_offset: Option<f32>,
    follow_speed_cap: Option<f32>,
    riding_beside: Option<SpeederRaceRidePartner>,
    last_graph_edge_index: Option<usize>,
    owed_detour_seconds: f32,
    make_up_speed_factor: f32,
    is_snapped_to_line: bool,
    boost: SpeederRaceBoost,
    last_sequence_number: u64,
    progress: SpeederRaceProgress,
}

impl SpeederRaceNpcRacer {
    pub fn new(
        guid: u64,
        config_index: usize,
        config: &SpeederRaceStageConfig,
        start_grid_slot_index: usize,
        graph: Arc<SpeederRaceRacingGraph>,
        group_seed: u64,
        rng: &mut SmallRng,
    ) -> Option<Self> {
        let driver = &config.npc_driver;
        let npc_config = &config.npcs[config_index];

        let start_grid_pos = start_grid_world_pos(config, start_grid_slot_index);
        let label = npc_config.label();
        let mut route = SpeederRaceRoute::build_start_route(graph, rng)?;
        route.fork_seed = npc_config
            .fork_group
            .map(|group| group_seed ^ u64::from(group).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let forks = index_forks(&route.graph, &npc_config.forks, config.lap_count, &label);
        route.forks_by_point_index = forks.forks_by_point_index;
        route.detour_seconds_by_edge_index = forks.detour_seconds_by_edge_index;

        let start_route_distance = route.find_nearest_distance(start_grid_pos);
        let start_sample = route.sample_at(start_route_distance);
        let start_line_offset = start_sample.find_sideways_offset(start_grid_pos);
        let pos =
            start_sample.find_pos_beside(start_line_offset) + Vec3::Y * driver.standing_rest_height;

        // Client places an NPC's speeder facing `start_rot`, not along the racing line, so the
        // NPC starts with that yaw
        let start_grid_yaw_radians = config.start_rot.x.atan2(config.start_rot.z);
        let free_body = SpeederRaceFreeBody {
            pos: pos.xz(),
            speed: Vec2::ZERO,
            yaw_radians: start_grid_yaw_radians,
            angular_speed: 0.0,
            steering: 0.0,
        };

        Some(SpeederRaceNpcRacer {
            guid,
            name: label,
            name_id: npc_config.name_id,
            config_index,
            start_grid_slot_index,
            pace: npc_config.pace,
            route,
            route_distance: start_route_distance,
            line_offset: start_line_offset,
            lateral_speed: 0.0,
            start_line_offset,
            start_route_distance,
            pos,
            yaw_radians: start_grid_yaw_radians,
            line_yaw_radians: start_sample.yaw_radians,
            angular_speed: 0.0,
            pitch_radians: 0.0,
            free_body: Some(free_body),
            rider_reset: None,
            last_player_hit: None,
            last_speed: Vec2::ZERO,
            forward_speed: 0.0,
            steering: 0.0,
            is_throttle_pressed: false,
            throttle_level: 0.0,
            is_brake_pressed: false,
            speed: Vec3::ZERO,
            flight_vertical_speed: None,
            last_target_height: None,
            ground_height: start_sample.pos.y,
            rng: SmallRng::from_rng(&mut *rng).unwrap_or_else(|_| SmallRng::from_entropy()),
            avoidance_offset: None,
            ride_alongside_offset: None,
            follow_speed_cap: None,
            riding_beside: None,
            last_graph_edge_index: None,
            owed_detour_seconds: 0.0,
            make_up_speed_factor: 1.0,
            is_snapped_to_line: false,
            boost: SpeederRaceBoost::default(),
            last_sequence_number: 0,
            progress: SpeederRaceProgress::default(),
        })
    }

    pub fn forward(&self) -> Vec3 {
        forward_from_yaw(self.yaw_radians)
    }

    pub fn hull(&self, config: &SpeederRaceHitConfig) -> SpeederRaceHull {
        SpeederRaceHull::new(
            config,
            self.horizontal_pos(),
            horizontal_forward_from_yaw(self.yaw_radians),
        )
    }

    pub fn horizontal_speed(&self) -> Vec2 {
        match &self.free_body {
            Some(body) => body.speed,
            None => self.line_speed(),
        }
    }

    pub fn angular_speed(&self) -> f32 {
        match &self.free_body {
            Some(body) => body.angular_speed,
            None => self.angular_speed,
        }
    }

    pub fn horizontal_pos(&self) -> Vec2 {
        self.pos.xz()
    }

    pub fn pause_or_resume(&mut self, pause: bool, now: Instant) {
        if let Some(timer) = &mut self.rider_reset {
            timer.pause_or_resume(pause, now);
        }
        if let Some(timer) = &mut self.last_player_hit {
            timer.pause_or_resume(pause, now);
        }
    }

    pub fn apply_hit(
        &mut self,
        impulse: Vec2,
        contact_point: Vec2,
        mass: f32,
        inertia: f32,
        driver: &SpeederRaceNpcDriverConfig,
    ) {
        let arm = contact_point - self.horizontal_pos();
        let angular_speed_change = impulse.perp_dot(arm) / inertia;
        self.apply_impulse(impulse, angular_speed_change, mass, driver);
    }

    pub fn apply_impulse(
        &mut self,
        impulse: Vec2,
        angular_speed_change: f32,
        mass: f32,
        driver: &SpeederRaceNpcDriverConfig,
    ) {
        let mut body = self.free_body.unwrap_or(SpeederRaceFreeBody {
            pos: self.horizontal_pos(),
            speed: self.line_speed(),
            yaw_radians: self.yaw_radians,
            angular_speed: self.angular_speed,
            steering: 0.0,
        });

        let speed = body.speed + impulse / mass;
        let angular_speed = body.angular_speed + angular_speed_change;
        if !speed.is_finite() || !angular_speed.is_finite() {
            return;
        }

        let max_angular_speed = driver.max_angular_speed.to_radians();
        body.speed = speed.clamp_length_max(driver.max_speed);
        body.angular_speed = angular_speed.clamp(-max_angular_speed, max_angular_speed);
        self.forward_speed = body.speed.dot(body.forward()).max(0.0);
        self.free_body = Some(body);
    }

    pub fn drop_from_closed_road(&mut self, closed_edge_indices: &[usize]) {
        if self
            .route
            .drop_from_closed_road(self.pos, self.route_distance, closed_edge_indices)
        {
            self.line_offset = self
                .route
                .sample_at(self.route_distance)
                .find_sideways_offset(self.pos);
        }
    }

    pub fn step_physics(
        &mut self,
        config: &SpeederRaceStageConfig,
        track: Option<&Bvh>,
        top_speed: f32,
        time: Duration,
    ) {
        let driver = &config.npc_driver;
        let old_pos = self.pos;
        let previous_gate_pos = old_pos.xz();
        self.is_snapped_to_line = false;

        self.boost.tick();
        let physics = &config.speeder.physics;
        let trigger_push = self.force_trigger_push(config, time);
        let horizontal_trigger_push = trigger_push.xz();
        if horizontal_trigger_push != Vec2::ZERO {
            self.apply_impulse(
                horizontal_trigger_push * physics.mass * PHYSICS_STEP_SECONDS,
                0.0,
                physics.mass,
                &config.npc_driver,
            );
        }

        if let Some(body) = &self.free_body {
            self.forward_speed = body.speed.dot(body.forward()).max(0.0);
        }
        let forward_speed_before = self.forward_speed;
        self.update_make_up(driver);
        self.accelerate(driver, top_speed);

        self.route
            .extend_until(self.route_distance + driver.route.ahead, &mut self.rng);
        self.route
            .trim_before(self.route_distance - driver.route.behind);

        let route_distance_before = self.route_distance;
        let sample = match self.free_body {
            Some(body) => self.drive_free(
                config,
                track,
                body,
                self.forward_speed - forward_speed_before,
            ),
            None => self.drive_line(driver),
        };
        self.touch_pads(
            physics,
            &config.rules,
            route_distance_before,
            self.route_distance,
        );

        self.steering = (self.angular_speed / driver.full_steer_angular_speed).clamp(-1.0, 1.0);

        let half_len = config.hits.hull_len / 2.0;
        let front_height = self.route.sample_at(self.route_distance + half_len).pos.y;
        let back_height = self.route.sample_at(self.route_distance - half_len).pos.y;
        let pitch_slope = (front_height - back_height) / config.hits.hull_len;
        if self.flight_vertical_speed.is_none() {
            self.pitch_radians += (pitch_slope.atan() - self.pitch_radians)
                * driver.pitch_smoothing_fraction_per_step;
        }

        let old_height = match self.is_snapped_to_line {
            true => self.pos.y,
            false => old_pos.y,
        };
        let line_height_ahead = self
            .route
            .sample_at(
                self.route_distance
                    + self.forward_speed
                        * Duration::from_millis(driver.height_smoothing_millis.into())
                            .as_secs_f32(),
            )
            .pos
            .y;
        let line_ground_height = sample.pos.y.max(line_height_ahead);
        // The route's heights only roughly match the track, so they're used only where there's none
        let track_ground_height = track.and_then(|track| {
            average_ground_under_hull(
                track,
                self.horizontal_pos(),
                self.yaw_radians,
                old_height,
                half_len,
                driver,
            )
        });
        let track_ground_height = track_ground_height.filter(|ground| {
            let is_over_hole =
                self.free_body.is_none() && sample.pos.y - ground > driver.free_body_reset_drop;
            !is_over_hole
        });
        let moved_distance = horizontal(self.pos - old_pos).length();
        let max_climbable_height = self.ground_height + driver.climb_slope * moved_distance;
        let ground_height = match track_ground_height {
            // Such as the top of a wall the NPC was pushed into
            Some(ground_height) if ground_height > max_climbable_height => self.ground_height,
            Some(ground_height) => ground_height,
            None => line_ground_height,
        };

        let max_ground_rise = self.forward_speed.max(driver.min_climb_speed)
            * driver.climb_slope
            * PHYSICS_STEP_SECONDS;
        self.ground_height = ground_height.min(self.ground_height + max_ground_rise);
        self.pos.y = self.next_height(
            driver,
            physics.gravity - trigger_push.y,
            old_height,
            self.ground_height,
        );

        let old_vertical_speed = self.speed.y;
        self.speed = (self.pos - old_pos) / PHYSICS_STEP_SECONDS;
        // While following the ground, the vertical speed eases toward what the movement implies.
        // Otherwise a bump in the track would be sent as a sudden speed, and the NPC would leave
        // the ground at that speed
        if self.flight_vertical_speed.is_none() {
            self.speed.y =
                old_vertical_speed.lerp(self.speed.y, driver.height_smoothing_fraction_per_step);
        }
        if self.is_snapped_to_line {
            self.speed.y = 0.0;
        }

        if !self.progress.is_finished() {
            self.progress.update_lap_progress(
                &config.gates,
                previous_gate_pos,
                self.pos.xz(),
                time,
                Duration::ZERO,
            );
            if self.progress.laps >= config.lap_count {
                self.progress.status = SpeederRaceFinishStatus::Finished(time);
            }
        }
    }

    pub fn rest_height(&self, driver: &SpeederRaceNpcDriverConfig) -> f32 {
        let moving_fraction = (self.forward_speed / driver.full_rest_height_speed).min(1.0);
        driver
            .standing_rest_height
            .lerp(driver.rest_height, moving_fraction)
    }

    pub fn target_speed(&self, driver: &SpeederRaceNpcDriverConfig, top_speed: f32) -> f32 {
        let own_target_speed = self.own_target_speed(driver, top_speed);
        match self.riding_beside {
            Some(partner) => partner
                .target_speed
                .min(own_target_speed * (1.0 + driver.ride_alongside_overspeed)),
            None => self
                .follow_speed_cap
                .map_or(own_target_speed, |cap| own_target_speed.min(cap)),
        }
    }

    pub fn follow_speed_cap(
        &self,
        driver: &SpeederRaceNpcDriverConfig,
        own_progress: f32,
        remaining_progress: f32,
        candidates: &[SpeederRaceFollowCandidate],
    ) -> Option<f32> {
        if !self.can_follow(driver, remaining_progress) {
            return None;
        }

        self.leader(driver, own_progress, candidates).map(|leader| {
            let extra_gap = (leader.gap_ahead - driver.follow_gap).max(0.0);
            leader.speed + driver.follow_gap_gain * extra_gap
        })
    }

    pub fn ride_partner(
        &self,
        driver: &SpeederRaceNpcDriverConfig,
        own_progress: f32,
        remaining_progress: f32,
        min_sideways_gap: f32,
        players: &[(usize, SpeederRaceFollowCandidate)],
    ) -> Option<SpeederRaceRidePartner> {
        if !self.can_follow(driver, remaining_progress) {
            return None;
        }

        let npc_pos = self.horizontal_pos();
        let npc_forward = horizontal_forward_from_yaw(self.yaw_radians);
        let npc_right = horizontal_right_from_yaw(self.yaw_radians);

        players
            .iter()
            .filter(|(_, player)| !player.finished && player.is_near_in_race(driver, own_progress))
            .filter_map(|&(player_index, player)| {
                let gap_ahead = (player.pos - npc_pos).dot(npc_forward);
                let sideways_gap = (player.pos - npc_pos).dot(npc_right).abs();
                let is_already_riding_beside = self
                    .riding_beside
                    .is_some_and(|partner| partner.player_index == player_index);
                let ride_range = match is_already_riding_beside {
                    true => driver.ride_alongside_release_range,
                    false => driver.ride_alongside_range,
                };

                let is_within_ride_range = gap_ahead.abs() < ride_range;
                let is_beside_without_overlap =
                    (min_sideways_gap..=driver.follow_lateral_range).contains(&sideways_gap);
                (is_within_ride_range && is_beside_without_overlap).then_some((
                    player_index,
                    gap_ahead,
                    player.speed,
                ))
            })
            .min_by(|(_, first_gap_ahead, _), (_, second_gap_ahead, _)| {
                first_gap_ahead.abs().total_cmp(&second_gap_ahead.abs())
            })
            .map(|(player_index, gap_ahead, player_speed)| {
                let is_level_or_ahead = gap_ahead >= -driver.ride_alongside_lead;
                let target_speed = match is_level_or_ahead {
                    true => f32::INFINITY,
                    false => (player_speed
                        + driver.follow_gap_gain * (gap_ahead + driver.ride_alongside_lead))
                        .max(0.0),
                };
                SpeederRaceRidePartner {
                    player_index,
                    target_speed,
                }
            })
    }

    pub fn leader(
        &self,
        driver: &SpeederRaceNpcDriverConfig,
        own_progress: f32,
        candidates: &[SpeederRaceFollowCandidate],
    ) -> Option<SpeederRaceLeader> {
        let npc_pos = self.horizontal_pos();
        let npc_forward = horizontal_forward_from_yaw(self.yaw_radians);
        let npc_right = horizontal_right_from_yaw(self.yaw_radians);

        candidates
            .iter()
            .enumerate()
            .filter(|(_, candidate)| {
                let has_enough_pace = candidate
                    .npc_pace
                    .is_none_or(|pace| pace >= self.pace - driver.follow_pace_tolerance);
                let is_fast_enough = candidate.speed >= driver.follow_min_speed;
                !candidate.finished
                    && has_enough_pace
                    && is_fast_enough
                    && candidate.is_near_in_race(driver, own_progress)
            })
            .filter_map(|(candidate_index, candidate)| {
                let gap_ahead = (candidate.pos - npc_pos).dot(npc_forward);
                let sideways_gap = (candidate.pos - npc_pos).dot(npc_right);
                let is_ahead = gap_ahead > 0.0;
                let is_within_follow_distance = gap_ahead <= driver.follow_distance;
                let is_within_lateral_range = sideways_gap.abs() <= driver.follow_lateral_range;
                let is_close_enough =
                    is_ahead && is_within_follow_distance && is_within_lateral_range;
                is_close_enough.then_some(SpeederRaceLeader {
                    candidate_index,
                    gap_ahead,
                    speed: candidate.speed,
                })
            })
            .min_by(|first_leader, second_leader| {
                first_leader.gap_ahead.total_cmp(&second_leader.gap_ahead)
            })
    }

    pub fn snapshot_packet(&mut self, header: SpeederRaceHeader, top_speed_kmh: f32) -> Vec<u8> {
        self.last_sequence_number = self.last_sequence_number.saturating_add(1);
        let (forward, up) = self.orientation();

        let packet = GamePacket::serialize(&TunneledPacket {
            unknown1: true,
            inner: SpeederRaceServerUpdateSpeeder {
                header,
                guid: self.guid,
                pos: Pos3::from(self.pos),
                forward: Pos3::from(forward),
                up: Pos3::from(up),
                speed: Pos3::from(self.speed),
                angular_speed: Pos3::from(Vec3::Y * self.angular_speed),
                steering: self.steering,
                sequence_number: self.last_sequence_number,
                boost_key: false,
                boost_timer_seconds: self.boost.remaining_seconds,
                boost_pad_pulse: self.boost.pending_pad_pulse,
                is_boost_from_activated_pad: false,
                last_pad_slowdown: self.boost.last_pad_slows_down,
                is_throttle_pressed: self.is_throttle_pressed,
                is_brake_pressed: self.is_brake_pressed,
                boost_chain_step: self.boost.chain_step,
                collisions: Vec::new(),
                current_speed_cap_kmh: top_speed_kmh,
                unused1: false,
            },
        });

        self.boost.pending_pad_pulse = false;
        packet
    }

    fn orientation(&self) -> (Vec3, Vec3) {
        let (sin_pitch, cos_pitch) = self.pitch_radians.sin_cos();
        let yaw_forward = self.forward();
        (
            yaw_forward * cos_pitch + Vec3::Y * sin_pitch,
            Vec3::Y * cos_pitch - yaw_forward * sin_pitch,
        )
    }

    fn apply_side_grip(&self, config: &SpeederRaceStageConfig, slip: f32) -> f32 {
        let physics = &config.speeder.physics;
        let mass = physics.mass;
        let inverse_mass = 1.0 / mass;
        let ride_height = self.rest_height(&config.npc_driver);
        let side_inverse_mass =
            inverse_mass + ride_height * ride_height / config.hits.roll_inertia(mass);
        let desired_impulse = WHEEL_SIDE_CORRECTION * slip / side_inverse_mass;

        let (grip, sliding_grip) = match self.boost.is_pad_effect_running() {
            true => (
                physics.boost_center_side_friction,
                physics.boost_center_side_friction_sliding,
            ),
            false => (
                physics.center_side_friction,
                physics.center_side_friction_sliding,
            ),
        };

        let normal_impulse = mass * physics.gravity * PHYSICS_STEP_SECONDS;
        let impulse = match desired_impulse.abs() >= grip * normal_impulse {
            true => desired_impulse.signum() * sliding_grip * normal_impulse,
            false => desired_impulse,
        };
        slip - impulse * inverse_mass
    }

    fn update_make_up(&mut self, driver: &SpeederRaceNpcDriverConfig) {
        let current_edge_index = self.route.graph_edge_at(self.route_distance);
        if current_edge_index != self.last_graph_edge_index {
            if let Some(detour_seconds) = current_edge_index
                .and_then(|edge_index| self.route.detour_seconds_by_edge_index.get(&edge_index))
            {
                self.owed_detour_seconds += detour_seconds.max(0.0);
            }
            self.last_graph_edge_index = current_edge_index;
        }

        if self.owed_detour_seconds > 0.0 && !self.progress.is_finished() {
            self.make_up_speed_factor = 1.0 + driver.detour_make_up_speed;
            let seconds_made_up_per_step =
                PHYSICS_STEP_SECONDS * (1.0 - 1.0 / self.make_up_speed_factor);
            self.owed_detour_seconds =
                (self.owed_detour_seconds - seconds_made_up_per_step).max(0.0);
        } else {
            self.make_up_speed_factor = 1.0;
        }
    }

    fn accelerate(&mut self, driver: &SpeederRaceNpcDriverConfig, top_speed: f32) {
        let speed_difference = self.target_speed(driver, top_speed) - self.forward_speed;
        if self.forward_speed < 1.0 && speed_difference <= 0.0 {
            self.throttle_level = 0.0;
        }

        if speed_difference > 0.0 {
            self.throttle_level =
                (self.throttle_level + driver.throttle_ramp_rate * PHYSICS_STEP_SECONDS).min(1.0);
        }

        let gear_acceleration = driver
            .gear_accelerations
            .iter()
            .find(|(shift_speed, _)| self.forward_speed < *shift_speed)
            .or(driver.gear_accelerations.last())
            .map_or(0.0, |&(_, acceleration)| acceleration);
        let acceleration = match (speed_difference > 0.0, self.progress.is_finished()) {
            (true, _) => gear_acceleration * self.throttle_level + self.boost.boost_acceleration,
            (false, true) => driver.finish_deceleration.min(driver.braking),
            (false, false) => driver.braking,
        };

        let max_speed_change = acceleration.max(0.0) * PHYSICS_STEP_SECONDS;
        self.forward_speed += speed_difference.clamp(-max_speed_change, max_speed_change);
        self.is_throttle_pressed = speed_difference > driver.speed_epsilon;
        self.is_brake_pressed = speed_difference < -driver.speed_epsilon;
    }

    fn own_target_speed(&self, driver: &SpeederRaceNpcDriverConfig, top_speed: f32) -> f32 {
        if self.progress.is_finished() {
            return 0.0;
        }

        let curvature = self.route.sample_at(self.route_distance).curvature;
        let tightness = (1.0 - self.line_offset * curvature).clamp(MIN_TIGHTNESS, 1.0);

        let pace = self.pace * self.make_up_speed_factor;
        let boosted_top_speed = pace * self.boost.speed_factor() * top_speed;
        let corner_speed_limit =
            self.route
                .speed_limit(self.route_distance, driver, self.forward_speed)
                * pace
                * tightness.sqrt();
        boosted_top_speed.min(corner_speed_limit)
    }

    fn line_speed(&self) -> Vec2 {
        let road_yaw_radians = self.route.sample_at(self.route_distance).yaw_radians;
        horizontal_forward_from_yaw(road_yaw_radians) * self.forward_speed
            + horizontal_right_from_yaw(road_yaw_radians) * self.lateral_speed
    }

    fn force_trigger_push(&self, config: &SpeederRaceStageConfig, time: Duration) -> Vec3 {
        let hits = &config.hits;
        let half_extents = Vec3::new(hits.hull_width, hits.hull_height, hits.hull_len);
        let body_yaw_radians = self
            .free_body
            .map_or(self.yaw_radians, |body| body.yaw_radians);

        config
            .packet_config
            .force_triggers
            .iter()
            .map(|trigger| {
                trigger.push_on_box(
                    || config.force_trigger_enabled(trigger, time),
                    config.speeder.physics.mass,
                    self.pos,
                    body_yaw_radians,
                    half_extents,
                )
            })
            .sum::<Vec3>()
    }

    fn drive_line(&mut self, driver: &SpeederRaceNpcDriverConfig) -> SpeederRaceRoadLineSample {
        let old_road_yaw_radians = self.route.sample_at(self.route_distance).yaw_radians;
        self.route_distance += self.forward_speed * PHYSICS_STEP_SECONDS;
        let sample = self.route.sample_at(self.route_distance);

        let lookahead_distance = (self.forward_speed
            * Duration::from_millis(driver.lookahead_millis.into()).as_secs_f32())
        .max(driver.min_lookahead);
        let target_sample = self
            .route
            .sample_at(self.route_distance + lookahead_distance);
        let offset_error = self.desired_offset(driver, &target_sample) - self.line_offset;
        let max_lateral_speed = driver
            .lane_change_speed
            .min(self.forward_speed * driver.max_lane_slope)
            .max(0.0);
        let desired_lateral_speed = (offset_error * self.forward_speed / lookahead_distance)
            .clamp(-max_lateral_speed, max_lateral_speed);

        let max_lateral_speed_change = driver.lane_acceleration * PHYSICS_STEP_SECONDS;
        self.lateral_speed += (desired_lateral_speed - self.lateral_speed)
            .clamp(-max_lateral_speed_change, max_lateral_speed_change);
        self.line_offset = (self.line_offset + self.lateral_speed * PHYSICS_STEP_SECONDS)
            .clamp(-sample.half_width, sample.half_width);

        let old_line_yaw_radians = self.line_yaw_radians;
        // Yaw increases to the left, while a positive lateral speed is to the right. An NPC that
        // rejoined facing elsewhere turns onto its movement no faster than it can steer
        let old_nose_radians = normalize_angle(old_line_yaw_radians - old_road_yaw_radians);
        let movement_nose_radians = -(self.lateral_speed / self.forward_speed.max(1.0)).atan();
        let max_turn_radians = driver.full_steer_angular_speed * PHYSICS_STEP_SECONDS;
        let nose_radians = old_nose_radians
            + normalize_angle(movement_nose_radians - old_nose_radians)
                .clamp(-max_turn_radians, max_turn_radians);
        self.line_yaw_radians = normalize_angle(sample.yaw_radians + nose_radians);
        self.angular_speed =
            normalize_angle(self.line_yaw_radians - old_line_yaw_radians) / PHYSICS_STEP_SECONDS;
        self.yaw_radians = self.line_yaw_radians;

        let line_pos = sample.find_pos_beside(self.line_offset);
        self.pos.x = line_pos.x;
        self.pos.z = line_pos.z;

        sample
    }

    fn slide_distance(&self, config: &SpeederRaceStageConfig, mut slip: f32) -> f32 {
        let mut distance = 0.0;
        while slip.abs() > config.npc_driver.speed_epsilon {
            let next_slip = self.apply_side_grip(config, slip);
            if next_slip.abs() >= slip.abs() {
                break;
            }
            slip = next_slip;
            distance += slip * PHYSICS_STEP_SECONDS;
        }
        distance
    }

    fn steer_push_acceleration(&self, config: &SpeederRaceStageConfig, steer: f32) -> f32 {
        if steer.abs() <= MIN_PUSH_STEER {
            return 0.0;
        }

        let physics = &config.speeder.physics;
        let (zero_steer_push, full_steer_push) = match self.boost.is_pad_effect_running() {
            true => (physics.boost_steer_push_zero, physics.boost_steer_push_full),
            false => (physics.steer_push_zero, physics.steer_push_full),
        };
        zero_steer_push.lerp(full_steer_push, steer.abs()) * steer.signum() / physics.mass
    }

    fn drive_free(
        &mut self,
        config: &SpeederRaceStageConfig,
        track: Option<&Bvh>,
        mut body: SpeederRaceFreeBody,
        acceleration: f32,
    ) -> SpeederRaceRoadLineSample {
        let driver = &config.npc_driver;
        let height = self.pos.y;
        let body_ground_height = height - self.rest_height(driver);
        let (old_body_pos, old_body_forward) = (body.pos, body.forward());
        let ground_pos = Vec3::new(body.pos.x, body_ground_height, body.pos.y);

        let travel_distance = body.speed.length() * PHYSICS_STEP_SECONDS;
        self.route_distance = self.route.find_nearest_distance_near(
            ground_pos,
            self.route_distance,
            travel_distance,
            driver,
        );

        if self.flight_vertical_speed.is_none()
            && self
                .route
                .divert_to_road_under(ground_pos, self.route_distance, driver)
        {
            self.route
                .extend_until(self.route_distance + driver.route.ahead, &mut self.rng);
        }

        let lookahead_distance = (self.forward_speed
            * Duration::from_millis(driver.lookahead_millis.into()).as_secs_f32())
        .max(driver.min_lookahead);
        let target_sample = self
            .route
            .sample_at(self.route_distance + lookahead_distance);
        let desired_offset = self.desired_offset(driver, &target_sample);
        // The steer push slides the body sideways much further than it turns it at low speed, so
        // the NPC aims from where the slide stops
        let slide_right = body.forward().perp();
        let slide_end_pos =
            body.pos + slide_right * self.slide_distance(config, body.speed.dot(slide_right));
        let to_aim_point = target_sample.pos.xz()
            + horizontal_right_from_yaw(target_sample.yaw_radians) * desired_offset
            - slide_end_pos;
        let min_travel_speed = driver.free_body_min_travel_speed;
        // Sliding sideways, such as from the steer push, isn't a direction of travel, so only forward
        // speed counts
        let travel_yaw_radians = match body.speed.dot(body.forward()) > min_travel_speed {
            true => body.speed.x.atan2(body.speed.y),
            false => body.yaw_radians,
        };

        let aim_yaw_radians = to_aim_point.x.atan2(to_aim_point.y);
        let max_lead_radians = driver.free_body_max_lead.to_radians();
        let lead_radians = normalize_angle(aim_yaw_radians - travel_yaw_radians)
            .clamp(-max_lead_radians, max_lead_radians);
        let desired_yaw_radians = travel_yaw_radians + lead_radians;

        let physics = &config.speeder.physics;
        let ramp_rate = match self.boost.is_pad_effect_running() {
            true => physics.boost_steering_ramp_rate,
            false => physics.steering_ramp_rate,
        };
        body.steer_toward(
            desired_yaw_radians,
            driver.free_body_key_press_angle.to_radians(),
            ramp_rate,
        );
        let steer = body.steering;

        body.angular_speed = YAW_STEP_FACTOR * body.angular_speed
            + (1.0 - YAW_STEP_FACTOR) * steer * driver.full_steer_angular_speed;
        body.yaw_radians =
            normalize_angle(body.yaw_radians + body.angular_speed * PHYSICS_STEP_SECONDS);

        let body_forward = body.forward();
        let body_right = body_forward.perp();
        // Positive steering turns away from body_right, and the push is toward the turn
        let pushed_slip = body.speed.dot(body_right)
            - self.steer_push_acceleration(config, steer) * PHYSICS_STEP_SECONDS;
        let slip = self.apply_side_grip(config, pushed_slip);
        let body_forward_speed = body.speed.dot(body_forward) + acceleration;
        body.speed = body_forward * body_forward_speed + body_right * slip;

        let hull_before = SpeederRaceHull::new(&config.hits, old_body_pos, old_body_forward);
        body.pos += body.speed * PHYSICS_STEP_SECONDS;

        // A wall only takes away an NPC's speed into it, without a bounce, as the client's physics
        // doesn't bounce speeders off walls either
        if let Some(track) = track {
            let hull_after = SpeederRaceHull::new(&config.hits, body.pos, body_forward);
            let deepest_correction = NPC_WALL_CAST_FRACTIONS
                .iter()
                .filter_map(|fraction| {
                    wall_correction(
                        track,
                        &hull_before,
                        &hull_after,
                        height + config.hits.hull_height * fraction,
                        driver.wall_max_normal_y,
                    )
                })
                .chain(find_push_from_raised_ground(
                    track,
                    &hull_before,
                    &hull_after,
                    height,
                    driver,
                ))
                .max_by(|first, second| first.depth.total_cmp(&second.depth));
            if let Some(SpeederRaceWallPush { normal, depth }) = deepest_correction {
                body.pos += normal * depth;
                body.speed -= normal * body.speed.dot(normal).min(0.0);
            }
        }

        let ground_pos = Vec3::new(body.pos.x, body_ground_height, body.pos.y);
        self.route_distance = self.route.find_nearest_distance_near(
            ground_pos,
            self.route_distance,
            travel_distance,
            driver,
        );

        let sample = self.route.sample_at(self.route_distance);
        let road_right = horizontal_right_from_yaw(sample.yaw_radians);
        let road_offset = sample.find_sideways_offset(ground_pos);
        let clamped_road_offset = road_offset.clamp(-sample.half_width, sample.half_width);

        if clamped_road_offset != road_offset && track.is_none() {
            body.pos += road_right * (clamped_road_offset - road_offset);
            let outward_speed = body.speed.dot(road_right);
            let is_moving_further_off_road =
                (road_offset > clamped_road_offset) == (outward_speed > 0.0);
            if is_moving_further_off_road {
                body.speed -= road_right * outward_speed;
            }
        }

        self.line_offset = clamped_road_offset;

        self.forward_speed = body.speed.dot(body_forward).max(0.0);
        self.yaw_radians = body.yaw_radians;
        self.angular_speed = body.angular_speed;
        self.pos.x = body.pos.x;
        self.pos.z = body.pos.y;

        let sideways_speed = body.speed.dot(road_right);
        let bend_lag_radians = sample.curvature.abs() * lookahead_distance / 2.0;
        let is_near_desired_offset = (clamped_road_offset - self.desired_offset(driver, &sample))
            .abs()
            < driver.free_body_exit_offset;
        let is_facing_along_road = normalize_angle(body.yaw_radians - sample.yaw_radians).abs()
            < driver.free_body_exit_yaw.to_radians() + bend_lag_radians;
        let is_barely_sliding = sideways_speed.abs() < driver.free_body_exit_slip;
        let is_angular_speed_near_road =
            (body.angular_speed - sample.curvature * self.forward_speed).abs()
                < driver.free_body_exit_angular_speed.to_radians();
        let can_change_lanes_within_full_steering =
            self.forward_speed * driver.full_steer_angular_speed > driver.lane_acceleration;
        let is_back_on_line = can_change_lanes_within_full_steering
            && is_near_desired_offset
            && is_facing_along_road
            && is_barely_sliding
            && is_angular_speed_near_road;

        let has_dropped_below_road =
            sample.pos.y + self.rest_height(driver) - height > driver.free_body_reset_drop;
        let has_fallen = has_dropped_below_road && self.flight_vertical_speed.is_none();

        match (is_back_on_line, has_fallen) {
            (true, _) => {
                self.free_body = None;
                // The NPC keeps how it's moving, even where it's facing elsewhere
                self.forward_speed = body
                    .speed
                    .dot(horizontal_forward_from_yaw(sample.yaw_radians))
                    .max(0.0);
                self.lateral_speed = sideways_speed;
                self.line_yaw_radians = body.yaw_radians;
            }
            (false, true) => {
                self.free_body = None;
                self.lateral_speed = 0.0;
                self.line_yaw_radians = sample.yaw_radians;
                self.ground_height = sample.pos.y;
                // Its position is reset, not only its height: the ground is measured under it, and
                // where it fell there is no road, so it would sink straight through
                let line_pos = sample.find_pos_beside(self.line_offset);
                self.pos = line_pos + Vec3::Y * self.rest_height(driver);
                self.flight_vertical_speed = None;
                self.last_target_height = None;
                self.is_snapped_to_line = true;
            }
            (false, false) => {
                self.free_body = Some(body);
                self.line_yaw_radians = sample.yaw_radians;
            }
        }

        sample
    }

    fn next_height(
        &mut self,
        driver: &SpeederRaceNpcDriverConfig,
        gravity: f32,
        old_height: f32,
        ground_height: f32,
    ) -> f32 {
        let rest_height = self.rest_height(driver);
        let target_height = ground_height + rest_height;

        let step_seconds = PHYSICS_STEP_SECONDS;
        if self.flight_vertical_speed.is_none() {
            let next_vertical_speed = self.speed.y - gravity * step_seconds;
            let next_clearance = old_height + next_vertical_speed * step_seconds - target_height;
            if next_clearance > driver.airborne_clearance {
                self.flight_vertical_speed = Some(self.speed.y);
            }
        }

        let height = match self.flight_vertical_speed {
            Some(vertical_speed) => {
                let vertical_speed = vertical_speed - gravity * step_seconds;
                let flown_height = old_height + vertical_speed * step_seconds;
                self.flight_vertical_speed =
                    (flown_height > target_height).then_some(vertical_speed);
                flown_height.max(target_height)
            }
            None => {
                let max_ground_change = self.forward_speed.max(driver.min_climb_speed)
                    * driver.follow_slope
                    * step_seconds;
                let ground_change = self.last_target_height.map_or(0.0, |last_target_height| {
                    (target_height - last_target_height)
                        .clamp(-max_ground_change, max_ground_change)
                });
                let followed_height = old_height + ground_change;
                followed_height.lerp(target_height, driver.height_smoothing_fraction_per_step)
            }
        };

        self.last_target_height = Some(target_height);
        height.max(ground_height + rest_height * driver.min_clearance_fraction)
    }

    fn touch_pads(
        &mut self,
        physics: &SpeederRacePhysicsConfig,
        rules: &SpeederRaceRulesConfig,
        from_distance: f32,
        to_distance: f32,
    ) {
        let trigger_half_width = physics.trigger_box_quarter_size.x * 2.0;
        let trigger_half_height = physics.trigger_box_quarter_size.y * 2.0;
        let pad_lead_distance = rules.pad_radius + physics.trigger_box_quarter_size.z * 2.0;

        for (_, pad) in self.route.pads_between(
            from_distance + pad_lead_distance,
            to_distance + pad_lead_distance,
        ) {
            let is_within_pad_sideways =
                (self.line_offset - pad.sideways_offset).abs() <= pad.radius + trigger_half_width;
            let is_within_pad_height =
                (self.pos.y - pad.height).abs() <= pad.radius + trigger_half_height;
            if is_within_pad_sideways && is_within_pad_height {
                self.boost.touch_pad(physics, rules, pad.slows_down);
            }
        }
    }

    fn seek_pads(
        &self,
        driver: &SpeederRaceNpcDriverConfig,
        sample: &SpeederRaceRoadLineSample,
        resting_offset: f32,
    ) -> f32 {
        let Some(seek_millis) = driver.pad_seek_millis else {
            return resting_offset;
        };

        let seek_distance = (self.forward_speed
            * Duration::from_millis(seek_millis.into()).as_secs_f32())
        .max(2.0 * driver.pad_min_ahead);
        let pads_ahead = || {
            self.route
                .pads_between(
                    self.route_distance + driver.pad_min_ahead,
                    self.route_distance + seek_distance,
                )
                .map(|(distance, pad)| (distance - self.route_distance, pad))
        };

        let mut desired_offset = pads_ahead()
            .filter(|(_, pad)| {
                let is_within_lane_shift =
                    (pad.sideways_offset - resting_offset).abs() <= driver.pad_max_lane_shift;
                !pad.slows_down && is_within_lane_shift
            })
            .min_by(|(first_distance, _), (second_distance, _)| {
                first_distance.total_cmp(second_distance)
            })
            .map_or(resting_offset, |(_, pad)| {
                pad.sideways_offset
                    .clamp(-sample.half_width, sample.half_width)
            });

        for (_, pad) in pads_ahead().filter(|(_, pad)| pad.slows_down) {
            let clearance = pad.radius + driver.pad_margin;
            if (desired_offset - pad.sideways_offset).abs() < clearance {
                let room_right = sample.half_width - (pad.sideways_offset + clearance);
                let room_left = (pad.sideways_offset - clearance) + sample.half_width;
                desired_offset = match room_right >= room_left {
                    true => pad.sideways_offset + clearance,
                    false => pad.sideways_offset - clearance,
                };
            }
        }

        desired_offset
    }

    fn desired_offset(
        &self,
        driver: &SpeederRaceNpcDriverConfig,
        sample: &SpeederRaceRoadLineSample,
    ) -> f32 {
        let resting_offset = self
            .ride_alongside_offset
            .unwrap_or(0.0)
            .clamp(-sample.half_width, sample.half_width);

        let unblended_offset = match self.avoidance_offset {
            Some(offset) => offset.clamp(-sample.half_width, sample.half_width),
            None => self.seek_pads(driver, sample, resting_offset),
        };

        let blend_fraction = ((self.route_distance - self.start_route_distance)
            / driver.lane_blend_distance)
            .clamp(0.0, 1.0);
        let blended_offset = self
            .start_line_offset
            .lerp(unblended_offset, blend_fraction);

        let turn_sign = sample.curvature.signum();
        let max_inside_offset =
            driver.max_inside_fraction / sample.curvature.abs().max(f32::EPSILON);
        match blended_offset * turn_sign > max_inside_offset {
            true => max_inside_offset * turn_sign,
            false => blended_offset,
        }
    }

    fn can_follow(&self, driver: &SpeederRaceNpcDriverConfig, remaining_progress: f32) -> bool {
        let is_on_line = self.free_body.is_none();
        let finished = self.progress.is_finished();
        let is_far_from_finish = remaining_progress > driver.follow_release_distance;
        is_on_line && !finished && is_far_from_finish
    }
}

pub fn process_speeder_race_packet(
    cursor: &mut Cursor<&[u8]>,
    sender: u32,
    game_server: &GameServer,
) -> Result<Vec<Broadcast>, ProcessPacketError> {
    let header = MinigameHeader::deserialize(cursor)?;
    let _sub_op_code_copy: i8 = DeserializePacket::deserialize(cursor)?;
    let op_code = SpeederRaceOpCode::try_from(header.sub_op_code);

    handle_minigame_packet_write(
        sender,
        game_server,
        &header,
        |_, _, _, _, shared_minigame_data, _| {
            let SharedMinigameTypeData::SpeederRace { game } = &mut shared_minigame_data.data
            else {
                let mut buffer = Vec::new();
                cursor.read_to_end(&mut buffer)?;
                return Err(ProcessPacketError::new(
                    ProcessPacketErrorType::UnknownOpCode,
                    format!(
                        "Received Speeder Race packet from unexpected game: {}, {buffer:x?}",
                        header.sub_op_code
                    ),
                ));
            };

            match op_code {
                Ok(SpeederRaceOpCode::ClientGameStateChanged) => {
                    let state_change = SpeederRaceClientGameStateChanged::deserialize(cursor)?;
                    game.state_changed(sender, state_change.state, Instant::now())
                }
                Ok(SpeederRaceOpCode::ClientUpdateSpeeder) => {
                    let update = SpeederRaceClientUpdateSpeeder::deserialize(cursor)?;
                    game.speeder_moved(sender, update, Instant::now())
                }
                Ok(SpeederRaceOpCode::BoostPadGroupActivateRequest) => {
                    let request = SpeederRaceBoostPadGroupActivateRequest::deserialize(cursor)?;
                    Ok(vec![Broadcast::Single(
                        sender,
                        vec![GamePacket::serialize(&TunneledPacket {
                            unknown1: true,
                            inner: SpeederRaceBoostPadGroupActivateResponse {
                                header: game
                                    .header(SpeederRaceOpCode::BoostPadGroupActivateResponse),
                                group_id: request.group_id,
                                group_activated: false,
                            },
                        })],
                    )])
                }
                Ok(SpeederRaceOpCode::SelectSpeeder) => {
                    let selection = SpeederRaceSelectSpeeder::deserialize(cursor)?;
                    game.select_speeder(sender, selection.item_guid)
                }
                _ => {
                    let mut buffer = Vec::new();
                    cursor.read_to_end(&mut buffer)?;
                    Err(ProcessPacketError::new(
                        ProcessPacketErrorType::UnknownOpCode,
                        format!(
                            "Unimplemented Speeder Race op code: {} {buffer:x?}",
                            header.sub_op_code
                        ),
                    ))
                }
            }
        },
    )
}

#[derive(Clone, Debug)]
pub struct SpeederRaceGame {
    config: Arc<SpeederRaceStageConfig>,
    group: MinigameMatchmakingGroup,
    player_states: Vec<SpeederRacePlayer>,
    npcs: Vec<SpeederRaceNpcRacer>,
    course: SpeederRaceCourse,
    phase: SpeederRacePhase,
    race_clock: MinigameStopwatch,
    npc_simulated_time: Duration,
    paused: bool,
    loading_stopwatch: MinigameStopwatch,
    track: Option<Arc<Bvh>>,
    boost_pads: Vec<(Vec3, f32)>,
    boost_pad_tree: SpeederRacePosTree<3>,
    script_runs: Vec<SpeederRaceScriptRun>,
}

impl SpeederRaceGame {
    pub fn new(
        config: Arc<SpeederRaceStageConfig>,
        members: &[u32],
        names: Vec<String>,
        group: MinigameMatchmakingGroup,
        course: SpeederRaceCourse,
        track: Option<Arc<Bvh>>,
    ) -> Self {
        Self::new_with_rng(
            config,
            members,
            names,
            group,
            course,
            track,
            SmallRng::from_entropy(),
        )
    }

    pub fn set_owned_speeders(&mut self, owned_item_guids: &[Vec<i32>]) {
        let known_item_guids = self.config.speeder_item_guids();

        for (player_state, item_guids) in self.player_states.iter_mut().zip(owned_item_guids) {
            for item_guid in item_guids {
                let is_known = known_item_guids.contains(item_guid);
                let is_already_owned = player_state.owned_speeders.contains(item_guid);
                if is_known && !is_already_owned {
                    player_state.owned_speeders.push(*item_guid);
                }
            }
        }
    }

    pub fn start(&self, sender: u32) -> Result<Vec<Vec<u8>>, ProcessPacketError> {
        let player_index = self.player_index(sender)?;

        let mut packets = vec![
            self.state_packet(SpeederRaceServerState::WaitingForClientRegistration),
            self.config_packet(),
            self.owned_speeder_list_packet(player_index),
        ];
        packets.extend(
            (self.player_states.len()..self.player_states.len().saturating_add(self.npcs.len()))
                .map(|racer_index| self.add_speeder_packet(player_index, racer_index)),
        );

        if self.active_player_count() > 1 {
            packets.push(GamePacket::serialize(&TunneledPacket {
                unknown1: true,
                inner: SpeederRaceSetMultiplayer {
                    header: self.header(SpeederRaceOpCode::SetMultiplayer),
                },
            }));
        }

        packets.push(self.state_packet(self.player_states[player_index].server_state));
        Ok(packets)
    }

    pub fn state_changed(
        &mut self,
        sender: u32,
        state: u32,
        now: Instant,
    ) -> Result<Vec<Broadcast>, ProcessPacketError> {
        let state = SpeederRaceClientState::try_from(state).map_err(|_| {
            ProcessPacketError::new(
                ProcessPacketErrorType::ConstraintViolated,
                format!("Player {sender} reported unknown Speeder Race state {state}"),
            )
        })?;
        let player_index = self.player_index(sender)?;
        // A client goes through its states in order, so a repeated or earlier one is ignored
        if Some(state) <= self.player_states[player_index].state {
            return Ok(Vec::new());
        }
        self.player_states[player_index].state = Some(state);

        let mut broadcasts = self.handle_state(sender, state, now)?;
        let player_state = &self.player_states[player_index];
        if player_state.has_all_speeders() && !player_state.pending_leaver_guids.is_empty() {
            let packets = player_state
                .pending_leaver_guids
                .iter()
                .map(|&guid| self.remove_speeder_packet(guid))
                .collect();
            broadcasts.push(Broadcast::Single(sender, packets));
            self.player_states[player_index]
                .pending_leaver_guids
                .clear();
        }

        Ok(broadcasts)
    }

    pub fn speeder_moved(
        &mut self,
        sender: u32,
        mut update: SpeederRaceClientUpdateSpeeder,
        now: Instant,
    ) -> Result<Vec<Broadcast>, ProcessPacketError> {
        let player_index = self.player_index(sender)?;
        let race_time = self.race_clock.elapsed(now);
        let update_gap = self.player_states[player_index]
            .last_update_received_at
            .replace(race_time)
            .map(|previous_received_at| race_time.saturating_sub(previous_received_at));
        let sent_at =
            self.player_states[player_index].estimate_sent_at(update.uptime_millis, race_time);
        if self.paused {
            self.player_states[player_index].record_dropped_update("the race was paused", sent_at);
            return Ok(Vec::new());
        }

        let is_ignoring_updates = self.player_states[player_index]
            .reset_watch
            .ignore_until
            .as_ref()
            .is_some_and(|timer| !timer.time_until_next_event(now).is_zero());
        if is_ignoring_updates {
            self.player_states[player_index]
                .record_dropped_update("it came just after a reset", sent_at);
            return Ok(Vec::new());
        }

        if !update_is_plausible(&update, &self.config) {
            return Ok(self.drop_update(
                player_index,
                &update,
                "a value was beyond the limits",
                sent_at,
                now,
            ));
        }

        normalize_orientation(&mut update);

        let teleport_slack = self.config.rules.limits.teleport_slack;
        self.credit_boost_pad(player_index, &update, sent_at);

        let player_state = &self.player_states[player_index];
        let remaining_teleport_slack_after = match (
            &self.phase,
            player_state.last_pos,
            player_state.last_pos_sent_at,
        ) {
            (SpeederRacePhase::Racing, Some(previous_pos), Some(last_pos_sent_at)) => {
                let max_jump_distance = player_state.remaining_teleport_slack
                    + self.max_travel_distance(player_index, last_pos_sent_at, sent_at);
                let jump_distance = Vec3::from(update.pos).xz().distance(previous_pos.xz());

                if jump_distance > max_jump_distance {
                    if !player_state.is_dropping_updates {
                        debug!("Speeder Race player {sender} moved {jump_distance:.1} m, further than the {max_jump_distance:.1} m its speed and slack allow");
                    }
                    return Ok(self.drop_update(
                        player_index,
                        &update,
                        "it moved too far",
                        sent_at,
                        now,
                    ));
                }

                (max_jump_distance - jump_distance).min(teleport_slack)
            }
            _ => teleport_slack,
        };

        if !self.boost_is_believed(player_index, &update, update_gap, sent_at) {
            return Ok(self.drop_update(
                player_index,
                &update,
                "it claimed a speed that no boost pad allowed",
                sent_at,
                now,
            ));
        }

        let player_state = &mut self.player_states[player_index];
        player_state.last_pos_sent_at = Some(sent_at);
        player_state.last_pos_uptime_millis = Some(update.uptime_millis);
        player_state.remaining_teleport_slack = remaining_teleport_slack_after;
        player_state.is_dropping_updates = false;
        player_state.reset_watch.dropping_since = None;

        let script_broadcast = match (&self.phase, update.script_trigger_id) {
            (SpeederRacePhase::Racing, 1..) => self
                .config
                .packet_config
                .script_triggers
                .iter()
                .position(|trigger| trigger.trigger_id == update.script_trigger_id)
                .and_then(|trigger_index| self.run_script_trigger(trigger_index, race_time)),
            _ => None,
        };

        let uptime_millis = update.uptime_millis;
        let reset_request = self.reset_decision(player_index, &update, sent_at, now);
        let mut broadcasts = match (&self.phase, self.player_states[player_index].is_racing()) {
            (SpeederRacePhase::Racing, true) => self.handle_contacts(player_index, &update, now),
            _ => Vec::new(),
        };
        broadcasts.append(&mut self.track_progress(player_index, update, now));
        broadcasts.extend(script_broadcast);

        if let Some(request) =
            reset_request.filter(|_| self.player_states[player_index].is_racing())
        {
            broadcasts.push(self.apply_reset(player_index, request, sent_at, uptime_millis, now));
        }

        Ok(broadcasts)
    }

    pub fn tick(&mut self, now: Instant, tick_duration: Duration) -> Vec<Broadcast> {
        if self.paused {
            return Vec::new();
        }

        let mut broadcasts = Vec::new();

        let loading_wait = Duration::from_millis(self.config.rules.loading_wait_millis.into());
        let is_loading = matches!(self.phase, SpeederRacePhase::Loading);
        let has_waited_for_loading = self.loading_stopwatch.elapsed(now) >= loading_wait;
        if is_loading && has_waited_for_loading {
            broadcasts.append(&mut self.pick_missing_speeders());
            broadcasts.push(self.start_countdown(now));
        }

        match &self.phase {
            SpeederRacePhase::Countdown { timer } if timer.time_until_next_event(now).is_zero() => {
                broadcasts.append(&mut self.start_race(now))
            }
            SpeederRacePhase::Countdown { .. } => broadcasts.append(&mut self.npc_snapshots()),
            SpeederRacePhase::Racing => broadcasts.append(&mut self.tick_race(now, tick_duration)),
            _ => {}
        }

        broadcasts
    }

    pub fn pause_or_resume(
        &mut self,
        sender: u32,
        pause: bool,
        now: Instant,
    ) -> Result<Vec<Broadcast>, ProcessPacketError> {
        self.player_index(sender)?;

        if self.player_states.len() > 1 {
            return Ok(Vec::new());
        }
        if pause == self.paused {
            return Ok(Vec::new());
        }

        match &mut self.phase {
            SpeederRacePhase::Countdown { timer } => timer.pause_or_resume(pause, now),
            SpeederRacePhase::Racing => self.race_clock.pause_or_resume(pause, now),
            _ => {}
        }

        self.loading_stopwatch.pause_or_resume(pause, now);
        self.player_states
            .iter_mut()
            .for_each(|player_state| player_state.pause_or_resume(pause, now));
        self.npcs
            .iter_mut()
            .for_each(|npc| npc.pause_or_resume(pause, now));
        self.paused = pause;

        Ok(Vec::new())
    }

    pub fn remove_player(
        &mut self,
        player: u32,
        minigame_status: &mut MinigameStatus,
    ) -> Result<MinigameRemovePlayerResult, ProcessPacketError> {
        let player_index = self.player_index(player)?;

        let now = Instant::now();
        let race_time = self.race_clock.elapsed(now);
        let player_state = &mut self.player_states[player_index];
        player_state.has_left = true;
        if !player_state.progress.is_finished() {
            player_state.progress.status = SpeederRaceFinishStatus::DidNotFinish;
        }

        let finish_time = player_state.progress.finish_time();
        let place = self.places()[player_index];
        let has_won = finish_time.is_some() && place < self.config.rules.winning_places;

        minigame_status.win_status.set_won(has_won);
        minigame_status.reward_credits = Some(match finish_time {
            Some(_) => self
                .config
                .rules
                .place_credits
                .get(place as usize)
                .copied()
                .unwrap_or(0),
            None => 0,
        });

        minigame_status.total_score = match finish_time {
            Some(finish_time) => i32::try_from(
                Duration::from_millis(u64::from(self.config.rules.score_time_ceiling_millis))
                    .saturating_sub(finish_time)
                    .as_millis(),
            )
            .unwrap_or(self.config.rules.dnf_score),
            None => self.config.rules.dnf_score,
        };

        minigame_status.score_entries.push(ScoreEntry {
            entry_text: "".to_string(),
            icon_set_id: 0,
            score_type: ScoreType::Total,
            score_count: minigame_status.total_score,
            score_max: 0,
            score_points: 0,
        });

        let mut broadcasts = self.status_broadcasts(race_time);
        broadcasts.append(&mut self.remove_speeder_broadcasts(player_index));
        broadcasts.extend(self.try_start_countdown(now));

        Ok(MinigameRemovePlayerResult {
            broadcasts,
            characters_to_remove: Vec::new(),
            end_game_for_all: self.active_players().is_empty(),
        })
    }

    // The podium seats each podium racer's character on a bike only as it starts, so players already
    // on it must keep the character of a player who leaves
    pub fn removal_recipients_to_skip(&self, player: u32) -> Vec<u32> {
        let Ok(player_index) = self.player_index(player) else {
            return Vec::new();
        };
        if !self.is_podium_racer(player_index) {
            return Vec::new();
        }

        self.player_states
            .iter()
            .filter(|viewer| !viewer.has_left && viewer.is_viewing_podium())
            .map(|viewer| viewer.guid)
            .collect()
    }

    pub fn restore_removed_player(
        &mut self,
        player: u32,
        rider_add_packets: impl FnOnce(Pos) -> Vec<Vec<u8>>,
    ) {
        let Ok(player_index) = self.player_index(player) else {
            return;
        };
        if !self.is_podium_racer(player_index) {
            return;
        }

        // High above the start, out of view until the podium moves the character to its bike
        let start_pos = self.config.start_pos;
        let hidden_pos = Pos {
            x: start_pos.x,
            y: start_pos.y + RESTORED_PLAYER_HEIGHT,
            z: start_pos.z,
            w: 1.0,
        };
        self.player_states[player_index].departed_rider_add_packets = rider_add_packets(hidden_pos);
    }

    fn is_podium_racer(&self, player_index: usize) -> bool {
        let podium_place_count = self
            .config
            .definition
            .packet_config
            .podium_placement_offsets
            .len();
        self.player_states[player_index].progress.is_finished()
            && (self.places()[player_index] as usize) < podium_place_count
    }

    pub fn header(&self, op_code: SpeederRaceOpCode) -> SpeederRaceHeader {
        SpeederRaceHeader::new(self.group.stage_guid, self.group.stage_group_guid, op_code)
    }

    pub fn select_speeder(
        &mut self,
        sender: u32,
        item_guid: i32,
    ) -> Result<Vec<Broadcast>, ProcessPacketError> {
        let player_index = self.player_index(sender)?;
        let choice_index = self
            .config
            .speeder_choices
            .iter()
            .position(|choice| choice.item_guid == item_guid)
            .ok_or_else(|| {
                ProcessPacketError::new(
                    ProcessPacketErrorType::ConstraintViolated,
                    format!("Player {sender} picked unknown speeder item {item_guid}"),
                )
            })?;

        let owns_speeder = self.player_states[player_index]
            .owned_speeders
            .contains(&item_guid);
        if !owns_speeder {
            return Err(ProcessPacketError::new(
                ProcessPacketErrorType::ConstraintViolated,
                format!("Player {sender} picked speeder item {item_guid}, which they do not own"),
            ));
        }

        if self.player_states[player_index]
            .speeder_choice_index
            .is_some()
        {
            return Ok(Vec::new());
        }

        self.player_states[player_index].speeder_choice_index = Some(choice_index);

        let mut broadcasts = vec![Broadcast::Single(
            sender,
            (0..self.player_states.len())
                .filter(|racer_index| {
                    let racer = &self.player_states[*racer_index];
                    let is_picker = *racer_index == player_index;
                    let has_picked = racer.speeder_choice_index.is_some();
                    is_picker || racer.has_left || has_picked
                })
                .map(|racer_index| self.add_speeder_packet(player_index, racer_index))
                .collect(),
        )];

        for (recipient_index, recipient) in self.player_states.iter().enumerate() {
            let is_picker = recipient_index == player_index;
            let has_picked = recipient.speeder_choice_index.is_some();
            if !is_picker && has_picked && !recipient.has_left {
                broadcasts.push(Broadcast::Single(
                    recipient.guid,
                    vec![self.add_speeder_packet(recipient_index, player_index)],
                ));
            }
        }

        Ok(broadcasts)
    }

    pub fn race_progresses(&self) -> Vec<f32> {
        let player_progresses = self.player_states.iter().map(|player_state| {
            let pos = player_state.last_pos.or_else(|| {
                Some(start_grid_world_pos(
                    &self.config,
                    player_state.start_grid_slot_index,
                ))
            });
            self.race_progress(&player_state.progress, pos)
        });
        let npc_progresses = self.npcs.iter().map(|npc| self.npc_race_progress(npc));
        player_progresses.chain(npc_progresses).collect()
    }

    pub fn places(&self) -> Vec<u32> {
        self.places_by_race_progress(&self.race_progresses())
    }

    fn new_with_rng(
        config: Arc<SpeederRaceStageConfig>,
        members: &[u32],
        names: Vec<String>,
        group: MinigameMatchmakingGroup,
        course: SpeederRaceCourse,
        track: Option<Arc<Bvh>>,
        mut rng: SmallRng,
    ) -> Self {
        let SpeederRaceStartGridSlots {
            player_slots,
            npc_slots,
        } = assign_start_grid_slots(
            config.start_grid.len(),
            members.len(),
            config.rules.start_grid_columns,
        );
        let player_states = members
            .iter()
            .zip(&player_slots)
            .enumerate()
            .map(|(player_index, (player, slot))| {
                let name = names.get(player_index).cloned().unwrap_or_default();
                SpeederRacePlayer::new(*player, name, *slot)
            })
            .collect();

        let boost_pads: Vec<(Vec3, f32)> = config
            .pad_definitions()
            .into_iter()
            .filter(|pad| !pad.slows_down)
            .map(|pad| (Vec3::new(pad.pos.x, pad.pos.y, pad.pos.z), pad.radius))
            .collect();
        let boost_pad_positions: Vec<[f32; 3]> =
            boost_pads.iter().map(|(pos, _)| pos.to_array()).collect();
        let boost_pad_tree = SpeederRacePosTree::new(&boost_pad_positions);

        let mut game = SpeederRaceGame {
            config,
            group,
            player_states,
            npcs: Vec::new(),
            course,
            phase: SpeederRacePhase::Loading,
            race_clock: MinigameStopwatch::new(None),
            npc_simulated_time: Duration::ZERO,
            paused: false,
            loading_stopwatch: MinigameStopwatch::new(Some(Instant::now())),
            track,
            boost_pads,
            boost_pad_tree,
            script_runs: Vec::new(),
        };

        let npc_count = game.config.npcs.len().min(npc_slots.len());
        let group_seed: u64 = rng.gen();

        game.npcs = (0..npc_count)
            .filter_map(|npc_index| {
                SpeederRaceNpcRacer::new(
                    speeder_race_npc_guid(u8::try_from(npc_index).ok()?),
                    npc_index,
                    &game.config,
                    npc_slots[npc_index],
                    game.course.graph.clone(),
                    group_seed,
                    &mut rng,
                )
            })
            .collect();

        game
    }

    // Sent once this player's client reports it's ready, because the client leaves a rider off its
    // speeder if the rider loads before the speeder does
    fn npc_rider_packets(&self) -> Vec<Vec<u8>> {
        self.npcs
            .iter()
            .map(|npc| {
                let rider_model_id = self.config.npcs[npc.config_index]
                    .rider_model_id
                    .unwrap_or(self.config.npc_driver.rider_model_id);
                let pos = Pos {
                    x: npc.pos.x,
                    y: npc.pos.y,
                    z: npc.pos.z,
                    w: 0.0,
                };

                GamePacket::serialize(&TunneledPacket {
                    unknown1: true,
                    inner: add_rider_npc(npc.guid, rider_model_id, pos),
                })
            })
            .collect()
    }

    // Applies this player's hits to the NPCs and returns their snapshots to send at once. Otherwise
    // this player's client would leave each NPC where its own physics pushed it
    fn handle_contacts(
        &mut self,
        player_index: usize,
        update: &SpeederRaceClientUpdateSpeeder,
        now: Instant,
    ) -> Vec<Broadcast> {
        let hits = &self.config.hits;
        let mass = self.config.speeder.physics.mass;
        let inertia = hits.yaw_inertia(mass);
        let rider_reset_delay = Duration::from_millis(hits.rider_reset_millis.into());
        let race_time = self.race_clock.elapsed(now);
        let sent_at = self.player_states[player_index]
            .last_pos_sent_at
            .unwrap_or(race_time);
        let max_speed = self.max_player_speed(player_index, sent_at);
        let player_state = &mut self.player_states[player_index];

        let pos = Vec3::from(update.pos).xz();
        let speed = Vec3::from(update.speed).xz();
        let yaw_radians = update.forward.x.atan2(update.forward.z);
        let SpeederRaceMotion {
            speed: measured_speed,
            angular_speed,
        } = player_state.motion.measure(
            player_state.last_pos_sent_at.unwrap_or(race_time),
            pos,
            yaw_radians,
            &self.config.rules.limits,
        );

        let measured_speed = measured_speed.clamp_length_max(max_speed);
        let corner_radius = Vec2::new(hits.hull_len, hits.hull_width).length() / 2.0;
        let max_angular_speed = max_speed / corner_radius;
        let angular_speed = angular_speed.clamp(-max_angular_speed, max_angular_speed);

        let speed_change = player_state
            .last_speed
            .replace(speed)
            .map_or(0.0, |previous_speed| (speed - previous_speed).length());
        let mut was_player_hit = speed_change > hits.rider_reset_speed_change;

        let player_hull = SpeederRaceHull::new(hits, pos, Vec3::from(update.forward).xz());
        player_state.body = Some(SpeederRacePlayerBody {
            hull: player_hull,
            speed: measured_speed,
            angular_speed,
        });

        let physics = &self.config.speeder.physics;
        let angular_speed_change = player_state
            .last_angular_speed
            .replace(update.angular_speed.y)
            .map(|angular_speed_before| {
                let target_angular_speed = update.steering * physics.yaw_rate_grounded;
                let expected_angular_speed = YAW_STEP_FACTOR * angular_speed_before
                    + (1.0 - YAW_STEP_FACTOR) * target_angular_speed;
                (update.angular_speed.y - expected_angular_speed) / YAW_STEP_FACTOR
            });

        let mut new_hits: Vec<(usize, _, _)> = Vec::new();
        let mut is_hit_by_this_update = vec![false; self.npcs.len()];
        for collision in &update.collisions {
            if collision.from_server {
                continue;
            }

            let are_records_full = player_state.remaining_contact_seconds_by_guid.len()
                >= self.config.rules.limits.max_contact_records;
            let is_recorded = player_state
                .remaining_contact_seconds_by_guid
                .contains_key(&collision.guid);
            if are_records_full && !is_recorded {
                continue;
            }

            let last_lifetime_seconds = player_state
                .remaining_contact_seconds_by_guid
                .insert(collision.guid, collision.remaining_lifetime_seconds);
            let is_new_contact = last_lifetime_seconds.is_none_or(|last_lifetime_seconds| {
                collision.remaining_lifetime_seconds > last_lifetime_seconds
            });
            if !is_new_contact {
                continue;
            }
            was_player_hit = true;

            // NPC GUIDs rise with their order in the list
            let Ok(npc_index) = self
                .npcs
                .binary_search_by_key(&collision.guid, |npc| npc.guid)
            else {
                continue;
            };
            self.npcs[npc_index].rider_reset =
                Some(MinigameCountdown::new_with_event(rider_reset_delay, now));
            let contact = hull_contact(&player_hull, &self.npcs[npc_index].hull(hits));
            if -contact.penetration > hits.max_hit_gap {
                continue;
            }

            // This player's client keeps each contact for `CONTACT_LIFETIME_SECONDS`, so two
            // hits on one NPC this close together aren't separate hits
            let was_hit_recently = self.npcs[npc_index]
                .last_player_hit
                .as_ref()
                .is_some_and(|last_hit| last_hit.elapsed(now) < min_hit_interval());
            if was_hit_recently || is_hit_by_this_update[npc_index] {
                continue;
            }

            if collision.summed_impulse < 0.0 {
                continue;
            }

            let closing_speed = (self.npcs[npc_index].horizontal_speed() - measured_speed)
                .dot(contact.normal)
                .max(0.0);
            let max_impulse = mass * (2.0 * closing_speed + hits.rider_reset_speed_change);
            is_hit_by_this_update[npc_index] = true;
            new_hits.push((
                npc_index,
                (-collision.summed_impulse * contact.normal).clamp_length_max(max_impulse),
                contact.point,
            ));
        }

        // A hit pushes the player and the NPC equally and oppositely through one point, so the
        // change in the player's spin shows where the collision push happens and where NPC spins
        let total_impulse: f32 = new_hits
            .iter()
            .map(|(_, impulse, _)| impulse.length())
            .sum();
        for (npc_index, impulse, point) in new_hits {
            let npc = &mut self.npcs[npc_index];
            match angular_speed_change {
                Some(angular_speed_change) if total_impulse > 0.0 => {
                    let arm = pos - npc.horizontal_pos();
                    let impulse_size = impulse.length();
                    let impulse_share = impulse_size / total_impulse;
                    let max_angular_impulse = arm.length() * impulse_size;
                    let player_angular_impulse = (inertia * angular_speed_change * impulse_share)
                        .clamp(-max_angular_impulse, max_angular_impulse);
                    let npc_angular_impulse = impulse.perp_dot(arm) - player_angular_impulse;
                    npc.apply_impulse(
                        impulse,
                        npc_angular_impulse / inertia,
                        mass,
                        &self.config.npc_driver,
                    );
                }
                _ => npc.apply_hit(impulse, point, mass, inertia, &self.config.npc_driver),
            }

            npc.last_player_hit = Some(MinigameStopwatch::new(Some(now)));
        }

        if was_player_hit {
            player_state.rider_reset =
                Some(MinigameCountdown::new_with_event(rider_reset_delay, now));
        }

        let mut is_npc_moved = is_hit_by_this_update;
        for npc_index in self.push_npcs_from_player(player_index, &is_npc_moved) {
            is_npc_moved[npc_index] = true;
        }
        self.npc_snapshots_of(&is_npc_moved)
    }

    fn track_progress(
        &mut self,
        player_index: usize,
        mut update: SpeederRaceClientUpdateSpeeder,
        now: Instant,
    ) -> Vec<Broadcast> {
        let gate_pos = Vec3::from(update.pos).xz();
        let race_time = self.race_clock.elapsed(now);
        let player_state = &mut self.player_states[player_index];
        let previous_gate_pos = player_state
            .last_pos
            .replace(Vec3::from(update.pos))
            .map(|last_pos| last_pos.xz());
        let (pos, speed) = (Vec3::from(update.pos), Vec3::from(update.speed));

        // Client reports touching a boost pad in only one update, so the touch is kept when a
        // newer update replaces the pending one
        if let Some(earlier_update) = &player_state.pending_update {
            update.boost_pad_pulse |= earlier_update.boost_pad_pulse;
        }
        player_state.pending_update = Some(update);

        let (SpeederRacePhase::Racing, Some(previous_gate_pos)) = (&self.phase, previous_gate_pos)
        else {
            return Vec::new();
        };
        if player_state.progress.status != SpeederRaceFinishStatus::Racing {
            return Vec::new();
        }

        let min_lap_time =
            duration_from_seconds(self.course.graph.loop_len / self.config.boost_speed);
        let completed_lap = player_state.progress.update_lap_progress(
            &self.config.gates,
            previous_gate_pos,
            gate_pos,
            race_time,
            min_lap_time,
        );

        let wrong_way_changed = player_state.wrong_way.update(
            &self.config.wrong_way,
            &self.course.graph,
            pos,
            speed,
            race_time,
        );

        if player_state.progress.laps >= self.config.lap_count {
            match race_time >= self.config.max_race_time() {
                true => player_state.progress.status = SpeederRaceFinishStatus::DidNotFinish,
                false => {
                    player_state.progress.status = SpeederRaceFinishStatus::Finished(race_time);
                    player_state.podium_timer = Some(MinigameCountdown::new_with_event(
                        self.config.podium_delay(),
                        now,
                    ));
                }
            }
        }

        match completed_lap || wrong_way_changed {
            true => self.status_broadcasts(race_time),
            false => Vec::new(),
        }
    }

    fn remove_speeder_broadcasts(&mut self, leaver_index: usize) -> Vec<Broadcast> {
        let guid = player_guid(self.player_states[leaver_index].guid);
        let has_leaver_picked = self.player_states[leaver_index]
            .speeder_choice_index
            .is_some();
        let mut broadcasts = Vec::new();
        let mut players_with_all_speeders = Vec::new();

        for recipient_index in 0..self.player_states.len() {
            let recipient = &self.player_states[recipient_index];
            if recipient_index == leaver_index
                || recipient.has_left
                || recipient.is_viewing_podium()
            {
                continue;
            }

            if recipient.has_all_speeders() {
                players_with_all_speeders.push(recipient.guid);
                continue;
            }

            let needs_leaver_speeder =
                !has_leaver_picked && recipient.speeder_choice_index.is_some();
            let player = recipient.guid;
            if needs_leaver_speeder {
                broadcasts.push(Broadcast::Single(
                    player,
                    vec![self.add_speeder_packet(recipient_index, leaver_index)],
                ));
            }

            let recipient = &mut self.player_states[recipient_index];
            if !recipient.pending_leaver_guids.contains(&guid) {
                recipient.pending_leaver_guids.push(guid);
            }
        }

        if !players_with_all_speeders.is_empty() {
            broadcasts.push(Broadcast::Multi(
                players_with_all_speeders,
                vec![self.remove_speeder_packet(guid)],
            ));
        }

        broadcasts
    }

    fn owned_speeder_list_packet(&self, player_index: usize) -> Vec<u8> {
        let owned_speeders = &self.player_states[player_index].owned_speeders;
        GamePacket::serialize(&TunneledPacket {
            unknown1: true,
            inner: SpeederRaceSpeederList {
                header: self.header(SpeederRaceOpCode::SpeederList),
                speeders: self
                    .config
                    .speeder_choices
                    .iter()
                    .filter(|choice| owned_speeders.contains(&choice.item_guid))
                    .map(|choice| SpeederRaceSpeederListEntry {
                        item_guid: choice.item_guid,
                        config_id: choice.config_id,
                        name: choice.texture_alias.clone(),
                    })
                    .collect(),
            },
        })
    }

    fn places_by_race_progress(&self, race_progresses: &[f32]) -> Vec<u32> {
        let racer_progress = self.racer_progress();
        let mut racer_indices_by_place: Vec<usize> = (0..racer_progress.len()).collect();

        racer_indices_by_place.sort_by(|&racer_index1, &racer_index2| {
            let (status1, status2) = (
                racer_progress[racer_index1].status,
                racer_progress[racer_index2].status,
            );

            match (status1, status2) {
                (
                    SpeederRaceFinishStatus::Finished(finish1),
                    SpeederRaceFinishStatus::Finished(finish2),
                ) => finish1.cmp(&finish2),
                _ => status1.cmp(&status2).then_with(|| {
                    race_progresses[racer_index2].total_cmp(&race_progresses[racer_index1])
                }),
            }
        });

        places_from_racer_indices(racer_indices_by_place)
    }

    fn projected_finish_seconds(&self, race_time: Duration) -> Vec<f32> {
        let finish_progress = self.finish_progress();
        let elapsed_seconds = race_time.as_secs_f32();
        let race_progresses = self.race_progresses();

        self.racer_progress()
            .into_iter()
            .zip(race_progresses)
            .enumerate()
            .map(|(racer_index, (progress, race_progress))| {
                if let Some(finish) = progress.finish_time() {
                    return finish.as_secs_f32();
                }
                let average_speed = race_progress / elapsed_seconds;
                let is_player = racer_index < self.player_states.len();
                let is_moving = average_speed > 0.0;
                if progress.did_not_finish() || is_player || !is_moving {
                    return f32::INFINITY;
                }
                elapsed_seconds + (finish_progress - race_progress).max(0.0) / average_speed
            })
            .collect()
    }

    fn start_race(&mut self, now: Instant) -> Vec<Broadcast> {
        self.phase = SpeederRacePhase::Racing;
        self.race_clock = MinigameStopwatch::new(Some(now));
        self.npc_simulated_time = Duration::ZERO;

        for player_state in &mut self.player_states {
            player_state.server_state = SpeederRaceServerState::Racing;
            player_state.last_pos = Some(start_grid_world_pos(
                &self.config,
                player_state.start_grid_slot_index,
            ));
            player_state.last_pos_sent_at = Some(Duration::ZERO);
            player_state.is_dropping_updates = false;
            player_state.reset_watch.dropping_since = None;
            player_state.motion.clear();
            player_state.remaining_teleport_slack = self.config.rules.limits.teleport_slack;
            player_state.pending_update = None;
        }

        let mut broadcasts = vec![Broadcast::Multi(
            self.active_players(),
            vec![self.state_packet(SpeederRaceServerState::Racing)],
        )];
        broadcasts.append(&mut self.status_broadcasts(Duration::ZERO));
        broadcasts
    }

    fn tick_race(&mut self, now: Instant, tick_duration: Duration) -> Vec<Broadcast> {
        let race_time = self.race_clock.elapsed(now);
        let mut broadcasts = Vec::new();

        if race_time >= self.config.max_race_time() {
            self.player_states
                .iter_mut()
                .filter(|player_state| !player_state.progress.is_finished())
                .for_each(|player_state| {
                    player_state.progress.status = SpeederRaceFinishStatus::DidNotFinish;
                });
        }

        let are_npcs_frozen = self.active_player_count() == 1 && self.are_players_done();

        let rider_reset_delay = Duration::from_millis(self.config.hits.rider_reset_millis.into());
        if !are_npcs_frozen {
            let steps_per_tick = tick_duration.as_nanos().div_ceil(PHYSICS_STEP.as_nanos());
            let max_steps = usize::try_from(steps_per_tick)
                .unwrap_or(usize::MAX)
                .max(1)
                .saturating_mul(self.config.rules.npc_catch_up_factor as usize);

            for npc_index in self.step_npcs_at_most(race_time, max_steps, &mut broadcasts) {
                self.npcs[npc_index].rider_reset =
                    Some(MinigameCountdown::new_with_event(rider_reset_delay, now));
            }
        }

        broadcasts.append(&mut self.show_podiums(now, race_time));
        broadcasts.append(&mut self.relay_updates());
        broadcasts.append(&mut self.npc_snapshots());
        broadcasts.append(&mut self.reset_riders(now));
        broadcasts.append(&mut self.status_broadcasts(race_time));

        let is_out_of_time = race_time >= self.config.max_race_time();
        let have_npcs_finished = self.npcs.iter().all(|npc| npc.progress.is_finished());
        let are_npcs_done = are_npcs_frozen || is_out_of_time || have_npcs_finished;
        if self.are_players_done() && are_npcs_done {
            self.phase = SpeederRacePhase::GameOver;
        }

        broadcasts
    }

    // A rider's hit animation loops until another animation replaces it, so each hit rider is put
    // back to idle shortly after the hit
    fn reset_riders(&mut self, now: Instant) -> Vec<Broadcast> {
        let take_if_due = |deadline: &mut Option<MinigameCountdown>| {
            deadline
                .take_if(|timer| timer.time_until_next_event(now).is_zero())
                .is_some()
        };

        let mut rider_guids = Vec::new();
        for player_state in &mut self.player_states {
            if take_if_due(&mut player_state.rider_reset) {
                rider_guids.push(player_guid(player_state.guid));
            }
        }
        for npc in &mut self.npcs {
            if take_if_due(&mut npc.rider_reset) {
                rider_guids.push(npc.guid);
            }
        }

        if rider_guids.is_empty() {
            return Vec::new();
        }

        let receivers = self.active_players();
        let packets = rider_guids
            .into_iter()
            .map(|guid| {
                GamePacket::serialize(&TunneledPacket {
                    unknown1: true,
                    inner: SetAnimation {
                        character_guid: guid,
                        animation_id: self.config.rules.rider_reset_animation_id,
                        animation_group_id: -1,
                        override_animation: false,
                    },
                })
            })
            .collect();

        vec![Broadcast::Multi(receivers, packets)]
    }

    fn npc_top_speed(&self) -> f32 {
        self.config.speeder.physics.top_speed_kmh / KMH_PER_METERS_PER_SECOND
    }

    #[cfg(test)]
    fn step_npcs(&mut self, race_time: Duration) -> BTreeSet<usize> {
        self.step_npcs_at_most(race_time, usize::MAX, &mut Vec::new())
    }

    fn update_avoidance(&mut self) {
        let hits = &self.config.hits;
        let driver = &self.config.npc_driver;
        let alongside_range = hits.hull_len + driver.avoid_along_margin;
        let clear_side_gap = hits.hull_width + driver.avoid_side_margin;

        let mut racers: Vec<(SpeederRaceRacerRef, SpeederRaceHull)> = self
            .npcs
            .iter()
            .enumerate()
            .filter(|(_, npc)| npc.free_body.is_none() && !npc.progress.is_finished())
            .map(|(npc_index, npc)| (SpeederRaceRacerRef::Npc(npc_index), npc.hull(hits)))
            .collect();
        racers.extend(
            self.player_states
                .iter()
                .enumerate()
                .filter(|(_, player_state)| player_state.is_racing())
                .filter_map(|(player_index, player_state)| {
                    player_state
                        .body
                        .map(|body| (SpeederRaceRacerRef::Player(player_index), body.hull))
                }),
        );

        for (npc_index, npc) in self.npcs.iter_mut().enumerate() {
            npc.avoidance_offset = None;
            npc.ride_alongside_offset = None;

            let own_racer = SpeederRaceRacerRef::Npc(npc_index);
            let Some(own_hull) = racers
                .iter()
                .find_map(|(racer, hull)| (*racer == own_racer).then_some(*hull))
            else {
                continue;
            };

            let own_right = own_hull.right();
            let ride_partner_racer = npc
                .riding_beside
                .map(|partner| SpeederRaceRacerRef::Player(partner.player_index));
            let mut nearest_blocker: Option<SpeederRaceLaneShift> = None;
            let mut ride_companion: Option<SpeederRaceLaneShift> = None;

            for &(other_racer, other_hull) in &racers {
                if other_racer == own_racer {
                    continue;
                }

                let center_offset = other_hull.center - own_hull.center;
                let along_gap = center_offset.dot(own_hull.forward);
                let side_gap = center_offset.dot(own_right);
                let is_alongside = along_gap.abs() < alongside_range;
                let is_in_the_way = side_gap.abs() < clear_side_gap;

                if is_alongside && is_in_the_way {
                    let is_later_npc = matches!(
                        other_racer,
                        SpeederRaceRacerRef::Npc(other_npc_index) if npc_index < other_npc_index
                    );
                    let away_sign = match side_gap {
                        side_gap if side_gap > 0.0 => -1.0,
                        side_gap if side_gap < 0.0 => 1.0,
                        _ if is_later_npc => -1.0,
                        _ => 1.0,
                    };
                    let offset_change = away_sign * (clear_side_gap - side_gap.abs());

                    if nearest_blocker.is_none_or(|blocker| side_gap.abs() < blocker.ranking_gap) {
                        nearest_blocker = Some(SpeederRaceLaneShift {
                            ranking_gap: side_gap.abs(),
                            offset_change,
                        });
                    }
                }

                let is_ride_partner = ride_partner_racer == Some(other_racer);
                let is_within_release_range = along_gap.abs() < driver.ride_alongside_release_range;
                let is_beside_without_overlap =
                    (hits.hull_width..driver.follow_lateral_range).contains(&side_gap.abs());
                let is_nearest_so_far =
                    ride_companion.is_none_or(|companion| along_gap.abs() < companion.ranking_gap);

                if is_ride_partner
                    && is_within_release_range
                    && is_beside_without_overlap
                    && is_nearest_so_far
                {
                    let side_sign = if side_gap < 0.0 { -1.0 } else { 1.0 };
                    let desired_side_gap = clear_side_gap + driver.ride_alongside_margin;
                    ride_companion = Some(SpeederRaceLaneShift {
                        ranking_gap: along_gap.abs(),
                        offset_change: side_gap - side_sign * desired_side_gap,
                    });
                }
            }

            npc.avoidance_offset =
                nearest_blocker.map(|blocker| npc.line_offset + blocker.offset_change);
            if npc.avoidance_offset.is_none() {
                npc.ride_alongside_offset =
                    ride_companion.map(|companion| npc.line_offset + companion.offset_change);
            }
        }
    }

    #[cfg(test)]
    fn update_follow_speed_caps(&mut self) {
        let player_progresses = self.player_follow_progresses();
        self.update_follow_speed_caps_from_progresses(&player_progresses);
    }

    fn resolve_npc_contacts(&mut self) -> Vec<usize> {
        let hits = &self.config.hits;
        let mass = self.config.speeder.physics.mass;
        let inertia = hits.yaw_inertia(mass);

        let speeds_before: Vec<Vec2> = self
            .npcs
            .iter()
            .map(SpeederRaceNpcRacer::horizontal_speed)
            .collect();

        // Hits only change the NPCs' speeds and spins, so their hulls stay the same throughout
        let hulls: Vec<SpeederRaceHull> = self.npcs.iter().map(|npc| npc.hull(hits)).collect();
        for npc_index1 in 0..self.npcs.len() {
            for npc_index2 in npc_index1.saturating_add(1)..self.npcs.len() {
                let (hull1, hull2) = (&hulls[npc_index1], &hulls[npc_index2]);
                if !hull1.may_overlap(hull2) {
                    continue;
                }

                let overlap = SpeederRaceHullOverlap::new(hull1, hull2);
                if overlap.penetration <= 0.0 {
                    continue;
                }

                let (npc1, npc2) = (&self.npcs[npc_index1], &self.npcs[npc_index2]);
                let contact = overlap.contact(hull1, hull2);

                let npc_point_speed = |npc: &SpeederRaceNpcRacer| {
                    point_speed(
                        npc.horizontal_speed(),
                        npc.angular_speed(),
                        contact.point - npc.horizontal_pos(),
                    )
                };
                let separating_speed =
                    (npc_point_speed(npc1) - npc_point_speed(npc2)).dot(contact.normal);
                let effective_mass = 2.0 / mass
                    + contact_inverse_turn_mass(&contact, npc1.horizontal_pos(), inertia)
                    + contact_inverse_turn_mass(&contact, npc2.horizontal_pos(), inertia);
                let impulse =
                    contact_impulse(contact.penetration, separating_speed, effective_mass);
                if impulse <= 0.0 {
                    continue;
                }

                let push = contact.normal * impulse;
                self.npcs[npc_index1].apply_hit(
                    push,
                    contact.point,
                    mass,
                    inertia,
                    &self.config.npc_driver,
                );
                self.npcs[npc_index2].apply_hit(
                    -push,
                    contact.point,
                    mass,
                    inertia,
                    &self.config.npc_driver,
                );
            }
        }

        for player_index in 0..self.player_states.len() {
            self.push_npcs_from_player(player_index, &[]);
        }

        // Gentler contacts aren't hits: NPCs rubbing against each other would otherwise keep
        // putting off the reset of their riders' hit animations
        let min_hit_speed_change = self.config.hits.rider_reset_speed_change;
        self.npcs
            .iter()
            .zip(speeds_before)
            .enumerate()
            .filter(|(_, (npc, speed_before))| {
                npc.horizontal_speed().distance_squared(*speed_before)
                    > min_hit_speed_change * min_hit_speed_change
            })
            .map(|(npc_index, _)| npc_index)
            .collect()
    }

    fn npc_snapshots(&mut self) -> Vec<Broadcast> {
        self.npc_snapshots_of(&vec![true; self.npcs.len()])
    }

    fn handle_state(
        &mut self,
        sender: u32,
        state: SpeederRaceClientState,
        now: Instant,
    ) -> Result<Vec<Broadcast>, ProcessPacketError> {
        let player_index = self.player_index(sender)?;

        match state {
            SpeederRaceClientState::ClientsReady => {
                let mut packets = self.npc_rider_packets();
                // A countdown that started without waiting for this player carries on
                let player_state = &mut self.player_states[player_index];
                if player_state.server_state == SpeederRaceServerState::WaitingForClientsReady {
                    let server_state = SpeederRaceServerState::WaitingForFlyOver;
                    player_state.server_state = server_state;
                    packets.push(self.state_packet(server_state));
                }
                Ok(vec![Broadcast::Single(sender, packets)])
            }
            SpeederRaceClientState::FlyOverFinished
                if self.player_states[player_index].server_state
                    != SpeederRaceServerState::WaitingForFlyOver =>
            {
                Ok(Vec::new())
            }
            SpeederRaceClientState::FlyOverFinished => {
                Ok(self.try_start_countdown(now).into_iter().collect())
            }
            // Client shows the results until the server reaches GameShutdown, so the server
            // never sends it. The player leaves with the results screen's Done button instead
            _ => Ok(Vec::new()),
        }
    }

    fn is_boosted(&self, player_index: usize, sent_at: Duration) -> bool {
        self.player_states[player_index]
            .boost_believed_during
            .as_ref()
            .is_some_and(|during| during.contains(&sent_at))
    }

    // A boost starts when the previous update was sent, so a long stretch of dropped updates
    // before a pad doesn't count as boosted
    fn max_travel_distance(&self, player_index: usize, from: Duration, to: Duration) -> f32 {
        let boosted_len = self.player_states[player_index]
            .boost_believed_during
            .as_ref()
            .map_or(Duration::ZERO, |during| {
                during.end.min(to).saturating_sub(during.start.max(from))
            });
        let cruise_len = to.saturating_sub(from);
        self.config.cruise_speed * cruise_len.as_secs_f32()
            + (self.config.boost_speed - self.config.cruise_speed) * boosted_len.as_secs_f32()
    }

    fn max_player_speed(&self, player_index: usize, sent_at: Duration) -> f32 {
        match self.is_boosted(player_index, sent_at) {
            true => self.config.boost_speed,
            false => self.config.cruise_speed,
        }
    }

    // An update's orientation can differ from the client's trigger box, so allow for a corner of
    // the box in any direction
    fn find_trigger_box_reach(&self) -> f32 {
        2.0 * Vec3::from(self.config.speeder.physics.trigger_box_quarter_size).length()
    }

    // Client can touch a pad partway through a long frame, between two updates
    fn passes_boost_pad(&self, from: Vec3, to: Vec3) -> bool {
        let reach = self.find_trigger_box_reach();
        let middle = (from + to) / 2.0;
        let search_radius = self.config.rules.pad_radius + reach + from.distance(to) / 2.0;
        self.boost_pad_tree
            .indices_within(middle.to_array(), search_radius)
            .into_iter()
            .any(|pad_index| {
                let (pad_pos, pad_radius) = self.boost_pads[pad_index];
                find_closest_on_segment(pad_pos, from, to).distance(pad_pos) <= pad_radius + reach
            })
    }

    // Done for every plausible update, even a dropped one, so a player whose updates are being
    // dropped still gets the boost from a pad they pass. The player's position is checked from
    // the last one they could have reached, so a teleported update can't pick a pad
    fn credit_boost_pad(
        &mut self,
        player_index: usize,
        update: &SpeederRaceClientUpdateSpeeder,
        sent_at: Duration,
    ) {
        let is_checking_boosts = self.config.rules.boost_check.is_some();
        let is_racing = matches!(self.phase, SpeederRacePhase::Racing);
        if !is_checking_boosts || !is_racing {
            return;
        }

        let pos = Vec3::from(update.pos);
        let player_state = &self.player_states[player_index];
        let (Some(last_pos), Some(last_pos_sent_at)) =
            (player_state.last_pos, player_state.last_pos_sent_at)
        else {
            return;
        };

        // Only a position the player could have reached from their last accepted one counts,
        // however many tiny steps a cheater splits the teleport into
        let max_reach = player_state.remaining_teleport_slack
            + self.config.boost_speed * sent_at.saturating_sub(last_pos_sent_at).as_secs_f32();
        if last_pos.xz().distance(pos.xz()) > max_reach {
            return;
        }

        let (from, from_sent_at) = player_state
            .last_boost_checked
            .unwrap_or((last_pos, last_pos_sent_at));
        let max_chord = self.config.rules.limits.teleport_slack
            + self.config.boost_speed * sent_at.saturating_sub(from_sent_at).as_secs_f32();
        if from.xz().distance(pos.xz()) > max_chord {
            return;
        }
        self.player_states[player_index].last_boost_checked = Some((pos, sent_at));

        if self.passes_boost_pad(from, pos) {
            let boost_window = duration_from_seconds(self.config.boost_window_seconds);
            let boost_start = match self.is_boosted(player_index, from_sent_at) {
                true => self.player_states[player_index]
                    .boost_believed_during
                    .as_ref()
                    .map_or(from_sent_at, |during| during.start),
                false => from_sent_at,
            };
            let player_state = &mut self.player_states[player_index];
            player_state.boost_believed_during =
                Some(boost_start..sent_at.saturating_add(boost_window));
            player_state.last_boost_pad_seen_at = Some(sent_at);
        }
    }

    fn boost_is_believed(
        &mut self,
        player_index: usize,
        update: &SpeederRaceClientUpdateSpeeder,
        update_gap: Option<Duration>,
        sent_at: Duration,
    ) -> bool {
        let is_checking_boosts = self.config.rules.boost_check.is_some();
        let is_racing = matches!(self.phase, SpeederRacePhase::Racing);
        if !is_checking_boosts || !is_racing {
            return true;
        }

        let pos = Vec3::from(update.pos);
        let is_boost_believed = self.is_boosted(player_index, sent_at);
        let speed_limit = self.max_player_speed(player_index, sent_at);
        let player_state = &mut self.player_states[player_index];
        let speed = Vec3::from(update.speed).xz().length();
        let speed_cap = update.current_speed_cap_kmh / KMH_PER_METERS_PER_SECOND;

        if speed > speed_limit || speed_cap > speed_limit {
            if !player_state.is_dropping_updates {
                let claim = match (speed > speed_limit, speed_cap > speed_limit) {
                    (true, true) => "speed and speed cap",
                    (true, false) => "speed",
                    _ => "speed cap",
                };
                let limit_reason = match is_boost_believed {
                    true => "with the highest boost",
                    false => "without a recent boost pad",
                };
                let last_pad_seen = match player_state.last_boost_pad_seen_at {
                    Some(seen_at) => {
                        format!("{:.1} s ago", sent_at.saturating_sub(seen_at).as_secs_f32())
                    }
                    None => "never".to_string(),
                };
                let update_gap = match update_gap {
                    Some(gap) => format!("{:.2} s", gap.as_secs_f32()),
                    None => "none".to_string(),
                };
                let last_drop = match player_state.last_dropped_update {
                    Some(dropped) => format!(
                        "{:.1} s ago because {}",
                        sent_at.saturating_sub(dropped.sent_at).as_secs_f32(),
                        dropped.reason
                    ),
                    None => "never".to_string(),
                };
                let nearest_pad_distance = self
                    .boost_pads
                    .iter()
                    .map(|(pad_pos, _)| pos.distance(*pad_pos))
                    .fold(f32::INFINITY, f32::min);
                info!(
                    "Speeder Race player {} reports a {claim} over the {speed_limit:.0} m/s limit {limit_reason} \
                    (speed {speed:.0} m/s; cap {speed_cap:.0} m/s; boost timer {:.1} s; last boost pad seen {last_pad_seen}; \
                    nearest boost pad {nearest_pad_distance:.1} m away; time since the previous update {update_gap}; \
                    last earlier dropped update {last_drop})",
                    player_state.guid,
                    update.boost_timer_seconds,
                );
            }
            player_state.is_dropping_updates = true;
            return false;
        }
        true
    }

    fn drop_update(
        &mut self,
        player_index: usize,
        update: &SpeederRaceClientUpdateSpeeder,
        reason: &'static str,
        sent_at: Duration,
        now: Instant,
    ) -> Vec<Broadcast> {
        let config = Arc::clone(&self.config);
        let is_racing = matches!(self.phase, SpeederRacePhase::Racing)
            && self.player_states[player_index].is_racing();
        let player_state = &mut self.player_states[player_index];

        player_state.record_dropped_update(reason, sent_at);
        if !player_state.is_dropping_updates {
            player_state.is_dropping_updates = true;
            info!(
                "Speeder Race is dropping updates from player {}: {reason}",
                player_state.guid
            );
        }

        let Some(reset) = config.rules.reset.as_ref() else {
            return Vec::new();
        };
        let reset_watch = &mut player_state.reset_watch;
        let dropping_duration = held_for(&mut reset_watch.dropping_since, is_racing, sent_at);
        let is_cooling_down = reset_watch.last_reset.as_ref().is_some_and(|last_reset| {
            last_reset.elapsed(now) < Duration::from_millis(reset.cooldown_millis.into())
        });
        if dropping_duration < Duration::from_millis(reset.stuck_millis.into()) || is_cooling_down {
            return Vec::new();
        }

        let Some(target) = player_state
            .last_pos
            .and_then(|last_pos| self.reset_target(player_index, last_pos, reset.back_distance))
        else {
            return Vec::new();
        };
        vec![self.apply_reset(
            player_index,
            SpeederRaceResetRequest {
                target,
                reason: "its updates were dropped",
            },
            sent_at,
            update.uptime_millis,
            now,
        )]
    }

    fn reset_decision(
        &mut self,
        player_index: usize,
        update: &SpeederRaceClientUpdateSpeeder,
        sent_at: Duration,
        now: Instant,
    ) -> Option<SpeederRaceResetRequest> {
        let config = Arc::clone(&self.config);
        let reset = config.rules.reset.as_ref()?;
        if !matches!(self.phase, SpeederRacePhase::Racing) {
            return None;
        }

        let player_state = &mut self.player_states[player_index];
        if !player_state.is_racing() {
            return None;
        }

        let reset_watch = &mut player_state.reset_watch;
        let speed_squared = Vec3::from(update.speed).length_squared();
        let is_trying_to_drive = update.is_throttle_pressed && !update.is_brake_pressed;
        let stuck_duration = held_for(
            &mut reset_watch.stuck_since,
            is_trying_to_drive && speed_squared < reset.stuck_speed * reset.stuck_speed,
            sent_at,
        );
        let flipped_duration = held_for(&mut reset_watch.flipped_since, update.up.y < 0.0, sent_at);

        let reason = if stuck_duration >= Duration::from_millis(reset.stuck_millis.into()) {
            "stuck"
        } else if flipped_duration >= Duration::from_millis(reset.flipped_millis.into()) {
            "upside down"
        } else if reset_watch
            .next_check
            .as_ref()
            .is_none_or(|timer| timer.time_until_next_event(now).is_zero())
        {
            reset_watch.next_check = Some(MinigameCountdown::new_with_event(
                Duration::from_millis(reset.check_interval_millis.into()),
                now,
            ));
            let is_below_road = self
                .course
                .graph
                .nearest_road_height(Vec3::from(update.pos))
                .is_some_and(|road_height| update.pos.y < road_height - reset.fall_depth);
            let fallen_duration = held_for(&mut reset_watch.fallen_since, is_below_road, sent_at);
            if fallen_duration < Duration::from_millis(reset.fall_millis.into()) {
                return None;
            }
            "off the track"
        } else {
            return None;
        };

        let is_cooling_down = reset_watch.last_reset.as_ref().is_some_and(|last_reset| {
            last_reset.elapsed(now) < Duration::from_millis(reset.cooldown_millis.into())
        });
        if is_cooling_down {
            return None;
        }

        let target =
            self.reset_target(player_index, Vec3::from(update.pos), reset.back_distance)?;
        Some(SpeederRaceResetRequest { target, reason })
    }

    fn reset_target(
        &self,
        player_index: usize,
        pos: Vec3,
        back_distance: f32,
    ) -> Option<SpeederRaceResetTarget> {
        let progress = &self.player_states[player_index].progress;
        let graph = &self.course.graph;
        let graph_sample_index =
            graph.find_sample_under(pos, self.course.lap_metrics.samples_for(progress))?;
        let sample = graph.find_sample_behind(graph_sample_index, back_distance, pos);
        Some(SpeederRaceResetTarget {
            pos: sample.pos + Vec3::Y * self.config.npc_driver.rest_height,
            yaw_radians: sample.yaw_radians,
        })
    }

    fn apply_reset(
        &mut self,
        player_index: usize,
        request: SpeederRaceResetRequest,
        sent_at: Duration,
        uptime_millis: u64,
        now: Instant,
    ) -> Broadcast {
        let SpeederRaceResetRequest {
            target: SpeederRaceResetTarget { pos, yaw_radians },
            reason,
        } = request;
        let grace_period = self
            .config
            .rules
            .reset
            .as_ref()
            .map_or(Duration::ZERO, |reset| {
                Duration::from_millis(reset.grace_millis.into())
            });
        let header = self.header(SpeederRaceOpCode::ResetSpeeder);
        let teleport_slack = self.config.rules.limits.teleport_slack;
        let player_state = &mut self.player_states[player_index];

        info!(
            "Speeder Race put player {}'s speeder back on the road ({reason})",
            player_state.guid
        );

        player_state.last_pos = Some(pos);
        player_state.last_pos_sent_at = Some(sent_at);
        player_state.last_pos_uptime_millis = Some(uptime_millis);
        player_state.is_dropping_updates = false;
        player_state.last_boost_checked = None;
        player_state.remaining_teleport_slack = teleport_slack;
        player_state.last_speed = None;
        player_state.last_angular_speed = None;
        player_state.motion.clear();
        player_state.body = None;
        player_state.pending_update = None;
        player_state.reset_watch.clear_timers();
        player_state.reset_watch.last_reset = Some(MinigameStopwatch::new(Some(now)));
        player_state.reset_watch.ignore_until =
            Some(MinigameCountdown::new_with_event(grace_period, now));

        Broadcast::Single(
            player_state.guid,
            vec![GamePacket::serialize(&TunneledPacket {
                unknown1: true,
                inner: SpeederRaceResetSpeeder {
                    header,
                    guid: player_guid(player_state.guid),
                    pos: Pos3::from(pos),
                    rot: Pos3::from(forward_from_yaw(yaw_radians)),
                },
            })],
        )
    }

    fn remove_speeder_packet(&self, guid: u64) -> Vec<u8> {
        GamePacket::serialize(&TunneledPacket {
            unknown1: true,
            inner: SpeederRaceRemoveSpeeder {
                header: self.header(SpeederRaceOpCode::RemoveSpeeder),
                guid,
            },
        })
    }

    fn player_index(&self, player: u32) -> Result<usize, ProcessPacketError> {
        self.player_states
            .iter()
            .position(|player_state| player_state.guid == player)
            .ok_or_else(|| {
                ProcessPacketError::new(
                    ProcessPacketErrorType::ConstraintViolated,
                    format!(
                        "Player {player} sent a Speeder Race packet for {:?}, which they aren't part of",
                        self.group
                    ),
                )
            })
    }

    fn are_players_done(&self) -> bool {
        self.player_states
            .iter()
            .filter(|player_state| !player_state.has_left)
            .all(|player_state| player_state.is_viewing_podium())
    }

    fn active_player_count(&self) -> usize {
        self.player_states
            .iter()
            .filter(|player_state| !player_state.has_left)
            .count()
    }

    fn active_players(&self) -> Vec<u32> {
        self.player_states
            .iter()
            .filter(|player_state| !player_state.has_left)
            .map(|player_state| player_state.guid)
            .collect()
    }

    fn state_packet(&self, state: SpeederRaceServerState) -> Vec<u8> {
        GamePacket::serialize(&TunneledPacket {
            unknown1: true,
            inner: SpeederRaceServerGameStateChanged {
                header: self.header(SpeederRaceOpCode::ServerGameStateChanged),
                state: state as u32,
            },
        })
    }

    fn config_packet(&self) -> Vec<u8> {
        let packet_config = &self.config.packet_config;
        GamePacket::serialize(&TunneledPacket {
            unknown1: true,
            inner: SpeederRaceConfig {
                header: self.header(SpeederRaceOpCode::Config),
                opponent_count: u32::try_from(
                    self.player_states
                        .len()
                        .saturating_add(self.npcs.len())
                        .saturating_sub(1),
                )
                .unwrap_or(u32::MAX),
                unused1: Default::default(),
                lap_count: self.config.lap_count,
                map_id: packet_config.map_id,
                podium_phase_one_seconds: Default::default(),
                boost_pads: self.config.pad_definitions(),
                flyover_animations: self
                    .config
                    .flyovers
                    .iter()
                    .map(|flyover| flyover.animation_id)
                    .collect(),
                flyover_seconds: self
                    .config
                    .flyovers
                    .iter()
                    .map(|flyover| flyover.seconds)
                    .collect(),
                // Client reads this list at the same random index it picks from the fly-over
                // animations, so it needs one entry per animation
                unused2: vec![0; self.config.flyovers.len()],
                script_actors: packet_config.script_actors.iter().map(Into::into).collect(),
                script_triggers: packet_config
                    .script_triggers
                    .iter()
                    .map(SpeederRaceScriptTriggerConfig::packet)
                    .collect(),
                script_effects: packet_config.script_effects.clone(),
                force_triggers: packet_config
                    .force_triggers
                    .iter()
                    .map(|trigger| trigger.packet(self.config.speeder.physics.mass))
                    .collect(),
                scripts: packet_config
                    .scripts
                    .iter()
                    .map(SpeederRaceScriptConfig::packet)
                    .collect(),
                assist_tiers: Vec::new(),
                countdown_script_name: packet_config
                    .countdown_script_name
                    .clone()
                    .unwrap_or_default(),
                unused3: Default::default(),
                unused4: Default::default(),
                lap_gate_actor: self.config.lap_gate_actor.clone().unwrap_or_default(),
                podium_pos: packet_config.podium_pos,
                podium_facing_axis: packet_config.podium_facing_axis,
                flyover_camera_pos: packet_config.flyover_camera_pos,
                podium_camera_animation_id: packet_config.podium_camera_animation_id.unwrap_or(0),
                podium_placement_offsets: packet_config.podium_placement_offsets.clone(),
                unused5: Default::default(),
                lap_gate_pos: self.config.lap_gate_pos,
                unused6: Default::default(),
                first_place_sound: packet_config.first_place_sound.clone().unwrap_or_default(),
                other_place_sound: packet_config.other_place_sound.clone().unwrap_or_default(),
                race_sound: packet_config.race_sound.clone().unwrap_or_default(),
            },
        })
    }

    fn speeder_config(&self, choice_index: Option<usize>) -> SpeederRaceSpeederConfig {
        let mut speeder = self.config.speeder.clone();
        if let Some(choice) = self
            .config
            .speeder_choices
            .get(choice_index.unwrap_or(0))
            .or_else(|| self.config.speeder_choices.first())
        {
            choice.apply_to_speeder(&mut speeder);
        }

        speeder
    }

    fn add_speeder_packet(&self, recipient_index: usize, racer_index: usize) -> Vec<u8> {
        let (racer_guid, speeder, start_grid_slot_index) = match self.player_states.get(racer_index)
        {
            Some(player_state) => (
                player_guid(player_state.guid),
                self.speeder_config(player_state.speeder_choice_index),
                player_state.start_grid_slot_index,
            ),
            None => {
                let npc = &self.npcs[racer_index.saturating_sub(self.player_states.len())];
                let npc_config = &self.config.npcs[npc.config_index];
                let choice_index = self
                    .config
                    .speeder_choices
                    .iter()
                    .position(|choice| choice.item_guid == npc_config.speeder_item_guid);

                (
                    npc.guid,
                    self.speeder_config(choice_index),
                    npc.start_grid_slot_index,
                )
            }
        };

        GamePacket::serialize(&TunneledPacket {
            unknown1: true,
            inner: SpeederRaceAddSpeeder {
                header: self.header(SpeederRaceOpCode::AddSpeeder),
                is_local: recipient_index == racer_index,
                racer_guid,
                speeder,
                pos: self.start_grid_pos(start_grid_slot_index),
                rot: self.config.start_rot,
                rider_guid: racer_guid,
            },
        })
    }

    fn start_grid_pos(&self, start_grid_slot_index: usize) -> Pos3 {
        Pos3::from(start_grid_world_pos(&self.config, start_grid_slot_index))
    }

    fn racer_progress(&self) -> Vec<&SpeederRaceProgress> {
        self.player_states
            .iter()
            .map(|player_state| &player_state.progress)
            .chain(self.npcs.iter().map(|npc| &npc.progress))
            .collect()
    }

    fn finish_progress(&self) -> f32 {
        self.course.lap_metrics.lap_progress * self.config.lap_count as f32
    }

    fn race_progress(&self, progress: &SpeederRaceProgress, pos: Option<Vec3>) -> f32 {
        let lap_metrics = &self.course.lap_metrics;
        let value = pos.and_then(|pos| {
            self.course
                .graph
                .find_progress(pos, lap_metrics.samples_for(progress))
        });
        lap_metrics.race_progress(progress, value)
    }

    fn npc_race_progress(&self, npc: &SpeederRaceNpcRacer) -> f32 {
        self.course.lap_metrics.race_progress_on_route(
            &npc.progress,
            npc.route.sample_at(npc.route_distance).progress,
        )
    }

    fn standings(&self) -> SpeederRaceStandings {
        let race_progresses = self.race_progresses();
        let places = self.places_by_race_progress(&race_progresses);
        SpeederRaceStandings {
            race_progresses,
            places,
        }
    }

    // Client replaces its whole list of racers with each status packet, so every packet carries
    // every racer
    fn status_packet(&self, recipient_index: usize, race_time: Duration) -> Vec<u8> {
        let standings = self.standings();
        self.status_packet_from_standings(
            recipient_index,
            race_time,
            &standings.race_progresses,
            &standings.places,
        )
    }

    fn status_packet_from_standings(
        &self,
        recipient_index: usize,
        race_time: Duration,
        race_progresses: &[f32],
        places: &[u32],
    ) -> Vec<u8> {
        let is_recipient_on_podium = self
            .player_states
            .get(recipient_index)
            .is_some_and(|recipient| recipient.is_viewing_podium());

        // When this player is the only one left and is on the podium, the NPCs stop driving, so the
        // ones still racing are shown as finished at the times they're projected to finish
        let projected_seconds = match (self.active_player_count(), is_recipient_on_podium) {
            (1, true) => Some(self.projected_finish_seconds(self.npc_simulated_time)),
            _ => None,
        };
        let projected_places = projected_seconds.as_deref().map(places_from_finish_times);
        let places = projected_places.as_deref().unwrap_or(places);

        let mut statuses: Vec<SpeederRaceStatus> = self
            .player_states
            .iter()
            .enumerate()
            .map(|(player_index, player_state)| {
                let progress = &player_state.progress;

                let is_recipient = player_index == recipient_index;
                let finished = progress.is_finished();
                let is_waiting_for_podium =
                    is_recipient && finished && !player_state.is_viewing_podium();
                let is_shown_finished = finished && !is_waiting_for_podium;

                let live_time = match progress.status {
                    SpeederRaceFinishStatus::DidNotFinish => Duration::ZERO,
                    SpeederRaceFinishStatus::Finished(_) if is_shown_finished => Duration::ZERO,
                    SpeederRaceFinishStatus::Finished(finish) => finish,
                    SpeederRaceFinishStatus::Racing => Duration::ZERO,
                };
                let finish_time = match progress.status {
                    SpeederRaceFinishStatus::Finished(finish) if is_shown_finished => finish,
                    SpeederRaceFinishStatus::Racing => race_time,
                    _ => Duration::ZERO,
                };

                SpeederRaceStatus {
                    guid: player_guid(player_state.guid),
                    name: player_state.name.clone(),
                    name_id: SHOW_NAME_ID,
                    unused1: 0,
                    laps: match (is_waiting_for_podium, progress.status) {
                        (true, _) => self.config.lap_count.saturating_sub(1),
                        // Max laps make the results screen show a ticking time for racers that have not finished
                        (false, SpeederRaceFinishStatus::Racing) if is_recipient_on_podium => {
                            self.config.lap_count
                        }
                        _ => progress.laps,
                    },
                    unused2: false,
                    place_index: places[player_index],
                    live_time_seconds: live_time.as_secs_f32(),
                    best_lap_seconds: progress.best_lap.unwrap_or_default().as_secs_f32(),
                    finish_time_seconds: finish_time.as_secs_f32(),
                    distance: race_progresses[player_index],
                    unused3: 0.0,
                    unused4: Pos::default(),
                    did_not_finish: progress.did_not_finish(),
                    assist_tier: ASSIST_TIER,
                    wrong_way: player_state.wrong_way.is_active
                        && !finished
                        && !progress.did_not_finish(),
                    minimap_x: 0.0,
                    minimap_z: 0.0,
                }
            })
            .chain(self.npcs.iter().enumerate().map(|(npc_index, npc)| {
                let progress = &npc.progress;
                let projected_finish = projected_seconds
                    .as_ref()
                    .map(|projected_finishes| {
                        projected_finishes[self.player_states.len().saturating_add(npc_index)]
                    })
                    .filter(|finish| !progress.is_finished() && finish.is_finite());

                SpeederRaceStatus {
                    guid: npc.guid,
                    name: npc.name.clone(),
                    name_id: npc.name_id,
                    unused1: 0,
                    laps: match (projected_finish, is_recipient_on_podium) {
                        (Some(_), _) => self.config.lap_count,
                        // Max laps make the results screen show a ticking time for racers that have not finished
                        (None, true) if !progress.is_finished() => self.config.lap_count,
                        (None, _) => progress.laps,
                    },
                    unused2: false,
                    place_index: places[self.player_states.len().saturating_add(npc_index)],
                    live_time_seconds: 0.0,
                    best_lap_seconds: progress.best_lap.unwrap_or_default().as_secs_f32(),
                    finish_time_seconds: match (progress.finish_time(), projected_finish) {
                        (Some(finish), _) => finish.as_secs_f32(),
                        (None, Some(finish)) => finish,
                        (None, None) => race_time.as_secs_f32(),
                    },
                    distance: race_progresses[self.player_states.len().saturating_add(npc_index)],
                    unused3: 0.0,
                    unused4: Pos::default(),
                    did_not_finish: false,
                    assist_tier: ASSIST_TIER,
                    wrong_way: false,
                    minimap_x: 0.0,
                    minimap_z: 0.0,
                }
            }))
            .collect();

        statuses.sort_by_key(|status| status.place_index);

        GamePacket::serialize(&TunneledPacket {
            unknown1: true,
            inner: SpeederRaceUpdatePlayerRaceStatus {
                header: self.header(SpeederRaceOpCode::UpdatePlayerRaceStatus),
                statuses,
            },
        })
    }

    fn status_broadcasts(&self, race_time: Duration) -> Vec<Broadcast> {
        let SpeederRaceStandings {
            race_progresses,
            places,
        } = &self.standings();
        self.player_states
            .iter()
            .enumerate()
            .filter(|(_, player_state)| !player_state.has_left)
            .map(|(player_index, player_state)| {
                Broadcast::Single(
                    player_state.guid,
                    vec![self.status_packet_from_standings(
                        player_index,
                        race_time,
                        race_progresses,
                        places,
                    )],
                )
            })
            .collect()
    }

    // Clients wait for every racer's speeder, so a player who never picks holds up the others
    fn pick_missing_speeders(&mut self) -> Vec<Broadcast> {
        let picks: Vec<(u32, i32)> = self
            .player_states
            .iter()
            .filter(|player_state| {
                !player_state.has_left && player_state.speeder_choice_index.is_none()
            })
            .filter_map(|player_state| {
                self.config
                    .speeder_choices
                    .iter()
                    .find(|choice| player_state.owned_speeders.contains(&choice.item_guid))
                    .map(|choice| (player_state.guid, choice.item_guid))
            })
            .collect();

        picks
            .into_iter()
            .flat_map(|(player, item_guid)| self.select_speeder(player, item_guid))
            .flatten()
            .collect()
    }

    fn try_start_countdown(&mut self, now: Instant) -> Option<Broadcast> {
        if !matches!(self.phase, SpeederRacePhase::Loading) {
            return None;
        }

        let have_fly_overs_finished = self
            .player_states
            .iter()
            .filter(|player_state| !player_state.has_left)
            .all(|player_state| {
                player_state.state >= Some(SpeederRaceClientState::FlyOverFinished)
            });
        have_fly_overs_finished.then(|| self.start_countdown(now))
    }

    fn start_countdown(&mut self, now: Instant) -> Broadcast {
        let mut timer = MinigameCountdown::new_with_event(COUNTDOWN, now);
        if self.paused {
            timer.pause_or_resume(true, now);
        }

        self.phase = SpeederRacePhase::Countdown { timer };
        self.player_states
            .iter_mut()
            .for_each(|player_state| player_state.server_state = SpeederRaceServerState::Countdown);

        Broadcast::Multi(
            self.active_players(),
            vec![self.state_packet(SpeederRaceServerState::Countdown)],
        )
    }

    fn show_podiums(&mut self, now: Instant, race_time: Duration) -> Vec<Broadcast> {
        let mut broadcasts = Vec::new();
        let departed_rider_add_packets: Vec<Vec<u8>> = self
            .player_states
            .iter()
            .flat_map(|player_state| player_state.departed_rider_add_packets.iter().cloned())
            .collect();

        for player_index in 0..self.player_states.len() {
            let player_state = &self.player_states[player_index];
            if player_state.has_left
                || player_state.is_viewing_podium()
                || !player_state.should_view_podium(now)
            {
                continue;
            }

            let player = player_state.guid;
            self.player_states[player_index].server_state = SpeederRaceServerState::RaceFinished;
            let mut packets = departed_rider_add_packets.clone();
            packets.push(self.status_packet(player_index, race_time));
            packets.push(self.state_packet(SpeederRaceServerState::RaceFinished));
            broadcasts.push(Broadcast::Single(player, packets));
        }

        broadcasts
    }

    fn relay_updates(&mut self) -> Vec<Broadcast> {
        let mut broadcasts = Vec::new();
        let max_speed = self.config.max_speed;
        let vertical_speed_cap =
            self.config.speeder.physics.vertical_speed_cap_kmh / KMH_PER_METERS_PER_SECOND;

        for player_index in 0..self.player_states.len() {
            let header = self.header(SpeederRaceOpCode::ServerUpdateSpeeder);
            let player_state = &mut self.player_states[player_index];
            if player_state.is_viewing_podium() {
                player_state.pending_update = None;
                continue;
            }
            let Some(update) = player_state.pending_update.take() else {
                continue;
            };

            player_state.last_relayed_sequence_number =
                player_state.last_relayed_sequence_number.saturating_add(1);
            let clamped_speed = clamp_speed(update.speed, max_speed, vertical_speed_cap);
            let packet = GamePacket::serialize(&TunneledPacket {
                unknown1: true,
                inner: SpeederRaceServerUpdateSpeeder {
                    header,
                    guid: player_guid(player_state.guid),
                    pos: update.pos,
                    forward: update.forward,
                    up: update.up,
                    speed: clamped_speed,
                    angular_speed: update.angular_speed,
                    steering: update.steering,
                    sequence_number: player_state.last_relayed_sequence_number,
                    boost_key: update.boost_key,
                    is_throttle_pressed: update.is_throttle_pressed,
                    is_brake_pressed: update.is_brake_pressed,
                    boost_chain_step: update.boost_chain_step,
                    collisions: Vec::new(),
                    current_speed_cap_kmh: update.current_speed_cap_kmh,
                    boost_timer_seconds: update.boost_timer_seconds,
                    boost_pad_pulse: update.boost_pad_pulse,
                    is_boost_from_activated_pad: update.is_boost_from_activated_pad,
                    last_pad_slowdown: update.last_pad_slowdown,
                    unused1: false,
                },
            });

            let receivers: Vec<u32> = self
                .player_states
                .iter()
                .enumerate()
                .filter(|(receiver_index, receiver)| {
                    *receiver_index != player_index && !receiver.has_left
                })
                .map(|(_, receiver)| receiver.guid)
                .collect();
            if !receivers.is_empty() {
                broadcasts.push(Broadcast::Multi(receivers, vec![packet]));
            }
        }

        broadcasts
    }

    // Countdown script and triggered scripts, with the race time each one started at in seconds
    fn started_scripts(&self) -> impl Iterator<Item = (&SpeederRaceScriptConfig, f32)> {
        let packet_config = &self.config.packet_config;
        let countdown_script = packet_config
            .scripts
            .iter()
            .find(|script| Some(&script.name) == packet_config.countdown_script_name.as_ref())
            .map(|script| (script, -COUNTDOWN.as_secs_f32()));
        let triggered_scripts = self.script_runs.iter().map(|run| {
            (
                &packet_config.scripts[run.script_index],
                run.started_at.as_secs_f32(),
            )
        });

        countdown_script.into_iter().chain(triggered_scripts)
    }

    // The client changes triggers only through script steps, which the server follows to know
    // which ones NPCs and players can still set off
    fn script_trigger_enabled(
        &self,
        trigger: &SpeederRaceScriptTriggerConfig,
        race_time: Duration,
    ) -> bool {
        self.started_scripts()
            .flat_map(|(script, start_seconds)| {
                script
                    .steps
                    .iter()
                    .map(move |step| (start_seconds + step.fire_seconds, step))
            })
            .filter(|(fire_seconds, step)| {
                step.step_type == SpeederRaceScriptStepType::SetScriptTriggerEnabled
                    && step.target_name == trigger.name
                    && *fire_seconds < race_time.as_secs_f32()
            })
            .max_by(|(seconds1, _), (seconds2, _)| seconds1.total_cmp(seconds2))
            .map_or(trigger.enabled, |(_, step)| step.enabled)
    }

    fn run_script_trigger(
        &mut self,
        trigger_index: usize,
        race_time: Duration,
    ) -> Option<Broadcast> {
        let packet_config = &self.config.packet_config;
        let trigger = &packet_config.script_triggers[trigger_index];
        if !self.script_trigger_enabled(trigger, race_time) {
            return None;
        }
        let script_index = packet_config
            .scripts
            .iter()
            .position(|script| script.name == trigger.script_name)?;
        let script = &packet_config.scripts[script_index];

        // Client ignores a script that's still running
        let script_seconds = script
            .steps
            .iter()
            .map(|step| step.fire_seconds + step.duration_seconds)
            .fold(0.0, f32::max);
        let is_running = self.script_runs.iter().any(|run| {
            run.script_index == script_index
                && race_time.saturating_sub(run.started_at).as_secs_f32() <= script_seconds
        });
        if is_running {
            return None;
        }

        let packet = GamePacket::serialize(&TunneledPacket {
            unknown1: true,
            inner: SpeederRaceRunScript {
                header: self.header(SpeederRaceOpCode::RunScript),
                script_name: script.name.clone(),
            },
        });
        self.script_runs.push(SpeederRaceScriptRun {
            script_index,
            started_at: race_time,
        });
        Some(Broadcast::Multi(self.active_players(), vec![packet]))
    }

    fn closed_road_edge_indices(&self, race_time: Duration) -> Vec<usize> {
        self.started_scripts()
            .flat_map(|(script, start_seconds)| {
                script.road_closures.iter().filter(move |road_closure| {
                    start_seconds + road_closure.fire_seconds < race_time.as_secs_f32()
                })
            })
            .filter_map(|road_closure| {
                self.course
                    .graph
                    .edge_between(road_closure.from, road_closure.to)
            })
            .map(|edge| edge.edge_index)
            .collect()
    }

    // NPCs have no client to report the triggers they enter
    fn run_entered_script_triggers(
        &mut self,
        old_npc_positions: &[Vec3],
        broadcasts: &mut Vec<Broadcast>,
    ) {
        let entered_trigger_indices: Vec<usize> = self
            .config
            .packet_config
            .script_triggers
            .iter()
            .enumerate()
            .filter(|(_, trigger)| {
                self.npcs
                    .iter()
                    .zip(old_npc_positions)
                    .any(|(npc, &old_pos)| !trigger.contains(old_pos) && trigger.contains(npc.pos))
            })
            .map(|(trigger_index, _)| trigger_index)
            .collect();

        for trigger_index in entered_trigger_indices {
            broadcasts.extend(self.run_script_trigger(trigger_index, self.npc_simulated_time));
        }
    }

    fn step_npcs_at_most(
        &mut self,
        race_time: Duration,
        max_steps: usize,
        broadcasts: &mut Vec<Broadcast>,
    ) -> BTreeSet<usize> {
        let top_speed = self.npc_top_speed();
        let min_hit_speed_change_per_step =
            self.config.hits.rider_reset_speed_change * PHYSICS_STEP_SECONDS / UPDATE_SECONDS;
        let min_hit_speed_change_squared =
            min_hit_speed_change_per_step * min_hit_speed_change_per_step;
        let mut hit_npc_indices = BTreeSet::new();
        let player_progresses = self.player_follow_progresses();
        let mut step_count = 0;

        while step_count < max_steps && self.is_npc_step_due(race_time) {
            step_count = step_count.saturating_add(1);
            self.npc_simulated_time = self.npc_simulated_time.saturating_add(PHYSICS_STEP);
            self.update_follow_speed_caps_from_progresses(&player_progresses);
            self.update_avoidance();

            let closed_edge_indices = self.closed_road_edge_indices(self.npc_simulated_time);
            let old_npc_positions: Vec<Vec3> = self.npcs.iter().map(|npc| npc.pos).collect();
            for npc in &mut self.npcs {
                npc.drop_from_closed_road(&closed_edge_indices);
                npc.step_physics(
                    &self.config,
                    self.track.as_deref(),
                    top_speed,
                    self.npc_simulated_time,
                );
            }

            hit_npc_indices.extend(self.resolve_npc_contacts());
            self.run_entered_script_triggers(&old_npc_positions, broadcasts);
            for (npc_index, npc) in self.npcs.iter_mut().enumerate() {
                let speed = npc.horizontal_speed();
                if speed.distance_squared(npc.last_speed) > min_hit_speed_change_squared {
                    hit_npc_indices.insert(npc_index);
                }
                npc.last_speed = speed;
            }
        }

        hit_npc_indices
    }

    fn is_npc_step_due(&self, race_time: Duration) -> bool {
        self.npc_simulated_time
            .checked_add(PHYSICS_STEP)
            .is_some_and(|next_step_time| next_step_time <= race_time)
    }

    fn player_follow_progresses(&self) -> Vec<Option<f32>> {
        self.player_states
            .iter()
            .map(|player_state| {
                player_state
                    .last_pos
                    .map(|pos| self.race_progress(&player_state.progress, Some(pos)))
            })
            .collect()
    }

    fn update_follow_speed_caps_from_progresses(&mut self, player_progresses: &[Option<f32>]) {
        let finish_progress = self.finish_progress();
        let min_follow_speed = self.config.npc_driver.follow_min_speed;
        let mut candidates: Vec<SpeederRaceFollowCandidate> = self
            .npcs
            .iter()
            .map(|npc| SpeederRaceFollowCandidate {
                npc_pace: Some(npc.pace),
                race_progress: self.npc_race_progress(npc),
                pos: npc.horizontal_pos(),
                speed: npc.forward_speed,
                finished: npc.progress.is_finished(),
            })
            .collect();

        let followable_players: Vec<(usize, SpeederRaceFollowCandidate)> = self
            .player_states
            .iter()
            .enumerate()
            .filter(|(_, player_state)| player_state.is_racing())
            .filter_map(|(player_index, player_state)| {
                let speed = player_state.body?.speed.length();
                let pos = player_state.last_pos?;
                let race_progress = player_progresses.get(player_index).copied().flatten()?;
                (speed >= min_follow_speed).then(|| {
                    let candidate = SpeederRaceFollowCandidate {
                        npc_pace: None,
                        race_progress,
                        pos: pos.xz(),
                        speed,
                        finished: false,
                    };
                    (player_index, candidate)
                })
            })
            .collect();
        candidates.extend(followable_players.iter().map(|&(_, candidate)| candidate));

        let driver = &self.config.npc_driver;
        let min_sideways_gap = self.config.hits.hull_width;
        let leader_indices: Vec<Option<usize>> = self
            .npcs
            .iter()
            .enumerate()
            .map(|(npc_index, npc)| {
                npc.leader(driver, candidates[npc_index].race_progress, &candidates)
                    .map(|leader| leader.candidate_index)
            })
            .collect();

        for (npc_index, npc) in self.npcs.iter_mut().enumerate() {
            let own_progress = candidates[npc_index].race_progress;
            let remaining_progress = finish_progress - own_progress;
            let partner = npc.ride_partner(
                driver,
                own_progress,
                remaining_progress,
                min_sideways_gap,
                &followable_players,
            );

            npc.riding_beside = partner;
            npc.follow_speed_cap = match partner {
                Some(_) => None,
                None => npc.follow_speed_cap(driver, own_progress, remaining_progress, &candidates),
            };
        }

        for (npc_index, leader_index) in leader_indices.into_iter().enumerate() {
            match leader_index
                .and_then(|leader_index| self.npcs.get_disjoint_mut([npc_index, leader_index]).ok())
            {
                Some([npc, leader]) => {
                    npc.route.leader_edge_indices.clear();
                    npc.route.leader_edge_indices.extend(
                        leader
                            .route
                            .edges
                            .iter()
                            .map(|route_edge| route_edge.graph_edge_index),
                    );
                }
                None => self.npcs[npc_index].route.leader_edge_indices.clear(),
            }
        }
    }

    fn push_npcs_from_player(
        &mut self,
        player_index: usize,
        is_npc_skipped: &[bool],
    ) -> Vec<usize> {
        let hits = &self.config.hits;
        let mass = self.config.speeder.physics.mass;
        let player_state = &self.player_states[player_index];
        if player_state.has_left || player_state.is_viewing_podium() {
            return Vec::new();
        }

        let Some(SpeederRacePlayerBody {
            hull: player_hull,
            speed: player_speed,
            angular_speed: player_angular_speed,
        }) = player_state.body
        else {
            return Vec::new();
        };
        let inertia = hits.yaw_inertia(mass);

        let mut pushed_npc_indices = Vec::new();
        for (npc_index, npc) in self.npcs.iter_mut().enumerate() {
            if is_npc_skipped.get(npc_index) == Some(&true) {
                continue;
            }

            let npc_hull = npc.hull(hits);
            if !player_hull.may_overlap(&npc_hull) {
                continue;
            }

            let overlap = SpeederRaceHullOverlap::new(&player_hull, &npc_hull);
            if overlap.penetration <= 0.0 {
                continue;
            }
            let contact = overlap.contact(&player_hull, &npc_hull);

            let player_point_speed = point_speed(
                player_speed,
                player_angular_speed,
                contact.point - player_hull.center,
            );
            let npc_point_speed = point_speed(
                npc.horizontal_speed(),
                npc.angular_speed(),
                contact.point - npc.horizontal_pos(),
            );
            let separating_speed = (player_point_speed - npc_point_speed).dot(contact.normal);
            let effective_mass = 2.0 / mass
                + contact_inverse_turn_mass(&contact, player_hull.center, inertia)
                + contact_inverse_turn_mass(&contact, npc.horizontal_pos(), inertia);
            let impulse = contact_impulse(contact.penetration, separating_speed, effective_mass);

            if impulse > 0.0 {
                npc.apply_hit(
                    -contact.normal * impulse,
                    contact.point,
                    mass,
                    inertia,
                    &self.config.npc_driver,
                );
                pushed_npc_indices.push(npc_index);
            }
        }

        pushed_npc_indices
    }

    fn npc_snapshots_of(&mut self, is_npc_included: &[bool]) -> Vec<Broadcast> {
        if !is_npc_included.contains(&true) {
            return Vec::new();
        }

        let top_speed_kmh = self.config.speeder.physics.top_speed_kmh;
        let group = self.group;
        let packets = self
            .npcs
            .iter_mut()
            .zip(is_npc_included)
            .filter(|(_, is_npc_included)| **is_npc_included)
            .map(|(npc, _)| {
                let header = SpeederRaceHeader::new(
                    group.stage_guid,
                    group.stage_group_guid,
                    SpeederRaceOpCode::ServerUpdateSpeeder,
                );
                npc.snapshot_packet(header, top_speed_kmh)
            })
            .collect();

        vec![Broadcast::Multi(self.active_players(), packets)]
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;

    use glam::{EulerRot, Quat};

    use super::*;
    use crate::game_server::{
        handlers::{
            character::MinigameWinStatus,
            minigame::{load_all_minigames, MinigameType, MinigameTypeData},
        },
        packets::speeder_race::SpeederRaceCollision,
    };

    const STAGE_GROUP_GUID: i32 = 4;
    const STAGE_GUID: i32 = 101;
    const TEST_PLAYER: u32 = 1;
    const TEST_TICK: Duration = Duration::from_millis(50);
    const SECOND_NPC: usize = 1;
    const FOURTH_NPC: usize = 3;
    const SIMULATION_STEP: Duration = Duration::from_millis(50);
    const TEST_SEED: u64 = 1;
    const HIT_IMPULSE: f32 = 2000.0;
    const HIT_SIDE_OFFSET: f32 = 0.8;
    const HIT_GAP: f32 = 4.6;
    const REPEAT_EXTRA_GAP: f32 = 1.0;
    const PRESS_DEPTH: f32 = 1.2;
    const PRESS_SPEED: f32 = 10.0;
    const HIT_SPEED_TOLERANCE: f32 = 2.0;
    const FAR_AWAY: f32 = 1000.0;
    const LOOP_POSITION_TOLERANCE: f32 = 20.0;
    const RECOVERY_TEST_SECONDS: u64 = 10;
    const HIT_WARMUP_SECONDS: u64 = 10;
    const MAX_YAW_CHANGE_RADIANS_PER_STEP: f32 = 0.1;
    const FAR_FACTOR: f32 = 10.0;
    const TRACK_TEST_OFFSET: usize = 4;
    const WRONG_WAY_SPEED: f32 = 20.0;
    const WRONG_WAY_STEP_MILLIS: u64 = 100;
    const REAR_END_OVERLAP: f32 = 1.0;
    const STRAIGHT_SEARCH_SECONDS: u32 = 300;
    const STRAIGHT_LEN_SAMPLES: usize = 12;
    const STRAIGHT_SAMPLE_SPACING: f32 = 5.0;
    const STRAIGHT_CURVATURE: f32 = 0.002;
    const REAR_END_CLOSING_SPEED: f32 = 10.0;
    const MIN_SPEED_EXCHANGE: f32 = 1.0;
    const OWN_PROGRESS: f32 = 1000.0;
    const LEADER_SPEED: f32 = 40.0;
    const LEADER_PACE_LEAD: f32 = 0.02;
    const MID_RACE_REMAINING: f32 = 5000.0;
    const PLACE_TEST_GAP: f32 = 5.0;
    const SIDE_OVERLAP: f32 = 0.05;
    const POINT_TOLERANCE: f32 = 0.01;
    const ANGULAR_SPEED_TOLERANCE: f32 = 1e-3;
    const PLAYER_ANGULAR_SPEED: f32 = 1.0;
    const SMALL_SLIP: f32 = 1.0;
    const LARGE_SLIP: f32 = 1000.0;
    const HELD_TOLERANCE: f32 = 1e-3;
    const FINISH_STOP_SECONDS: u64 = 60;
    const STOPPED_SPEED: f32 = 0.01;
    const PLACE_TEST_SEARCH_SECONDS: u32 = 120;
    const COAST_TEST_SECONDS: Duration = Duration::from_secs(150);
    const SNAPSHOT_PERIOD: Duration = Duration::from_millis(50);
    const MAX_COAST_ERROR: f32 = 0.5;
    const COAST_ERROR_QUANTILE_PERCENT: usize = 99;

    fn test_rng() -> SmallRng {
        SmallRng::seed_from_u64(TEST_SEED)
    }

    fn gate_center(gate: &SpeederRaceGate) -> Vec2 {
        gate.start.midpoint(gate.end)
    }

    fn test_gate(x: f32) -> SpeederRaceGate {
        SpeederRaceGate {
            start: Vec2::new(x, -1.0),
            end: Vec2::new(x, 1.0),
        }
    }

    fn point(x: f32) -> Vec2 {
        Vec2::new(x, 0.0)
    }

    fn contains(packet: &[u8], text: &str) -> bool {
        packet
            .windows(text.len())
            .any(|window| window == text.as_bytes())
    }

    fn status_of(game: &SpeederRaceGame) -> MinigameStatus {
        MinigameStatus {
            group: game.group,
            teleported_to_game: false,
            game_created: false,
            win_status: MinigameWinStatus::default(),
            score_entries: Vec::new(),
            total_score: 0,
            awarded_credits: 0,
            reward_credits: None,
            type_data: MinigameTypeData::Empty,
        }
    }

    fn edge_index(graph: &SpeederRaceRacingGraph, [from_id, to_id]: [u32; 2]) -> usize {
        graph
            .edge_between(from_id, to_id)
            .expect("the edge should be in the graph")
            .edge_index
    }

    fn warmed_up_racing_game() -> SpeederRaceGame {
        let mut game = test_race_game();
        game.phase = SpeederRacePhase::Racing;
        game.step_npcs(Duration::from_secs(HIT_WARMUP_SECONDS));
        game
    }

    fn racing_game_on_straight(npc_count: usize) -> SpeederRaceGame {
        let mut game = warmed_up_racing_game();
        drive_to_straight(&mut game, npc_count);
        game
    }

    fn update(
        pos: Vec3,
        forward: Vec3,
        collisions: Vec<SpeederRaceCollision>,
    ) -> SpeederRaceClientUpdateSpeeder {
        SpeederRaceClientUpdateSpeeder {
            guid: 0,
            pos: Pos3::from(pos),
            forward: Pos3::from(forward),
            up: Pos3::from(Vec3::Y),
            speed: Pos3::default(),
            angular_speed: Pos3::default(),
            steering: 0.0,
            boost_key: false,
            is_throttle_pressed: false,
            is_brake_pressed: false,
            world_contact_started: false,
            boost_timer_seconds: 0.0,
            boost_pad_pulse: false,
            is_boost_from_activated_pad: false,
            last_pad_slowdown: false,
            script_trigger_id: 0,
            boost_chain_step: 0,
            current_speed_cap_kmh: 0.0,
            collisions,
            uptime_millis: 0,
        }
    }

    fn contact(guid: u64, lifetime: f32, from_server: bool) -> SpeederRaceCollision {
        SpeederRaceCollision {
            guid,
            closing_speed: 0.0,
            remaining_lifetime_seconds: lifetime,
            from_server,
            summed_impulse: HIT_IMPULSE,
            bump_response: Pos::default(),
        }
    }

    fn drive_to_straight(game: &mut SpeederRaceGame, count: usize) {
        let is_straight_ahead = |game: &SpeederRaceGame| {
            let front = &game.npcs[0];
            (0..=STRAIGHT_LEN_SAMPLES).all(|sample_index| {
                let distance = front.route_distance + sample_index as f32 * STRAIGHT_SAMPLE_SPACING;
                let is_on_route = distance < front.route.end_distance;
                is_on_route && front.route.sample_at(distance).curvature.abs() < STRAIGHT_CURVATURE
            })
        };

        game.npcs.truncate(count);
        for _ in 0..STRAIGHT_SEARCH_SECONDS {
            if is_straight_ahead(game) {
                break;
            }
            game.step_npcs(game.npc_simulated_time + Duration::from_secs(1));
            game.npcs.truncate(count);
            for npc in &mut game.npcs {
                npc.progress.laps = 0;
                npc.progress.status = SpeederRaceFinishStatus::Racing;
            }
        }

        assert!(
            is_straight_ahead(game),
            "the route should have a straight stretch"
        );
    }

    fn leader_of(
        npc: &SpeederRaceNpcRacer,
        ahead: f32,
        sideways: f32,
        speed: f32,
    ) -> SpeederRaceFollowCandidate {
        let forward = horizontal_forward_from_yaw(npc.yaw_radians);
        let right = horizontal_right_from_yaw(npc.yaw_radians);
        SpeederRaceFollowCandidate {
            npc_pace: Some(npc.pace + LEADER_PACE_LEAD),
            race_progress: OWN_PROGRESS + ahead,
            pos: npc.horizontal_pos() + forward * ahead + right * sideways,
            speed,
            finished: false,
        }
    }

    fn graph_data(points: &str, edges: &str) -> SpeederRaceRacingGraphData {
        let point = |id: u32| format!("{{id: {id}, x: 0, y: 0, z: 0, yaw: !Radians 0, width: 10}}");
        let points: Vec<String> = points
            .split(',')
            .map(|id| point(id.trim().parse().unwrap()))
            .collect();

        serde_yaml::from_str(&format!(
            "points: [{}]
edges: {edges}
start_grid: 1
loop_start: 2",
            points.join(", ")
        ))
        .expect("the test graph should parse")
    }

    fn real_stage_config() -> Arc<SpeederRaceStageConfig> {
        let (configs, _) = load_all_minigames(Path::new("config"), &HashMap::new())
            .expect("minigames.yaml should load");
        let stage = configs
            .stage_config(STAGE_GROUP_GUID, STAGE_GUID)
            .expect("the speeder race stage should exist");
        let MinigameType::SpeederRace(config) = stage.stage_config.minigame_type() else {
            panic!("the stage should be a speeder race");
        };
        config.clone()
    }

    fn test_group() -> MinigameMatchmakingGroup {
        MinigameMatchmakingGroup {
            stage_group_guid: STAGE_GROUP_GUID,
            stage_guid: STAGE_GUID,
            creation_time: Instant::now(),
            owner_guid: TEST_PLAYER,
        }
    }

    fn npc_route_edges(
        game: &mut SpeederRaceGame,
        first_npc_index: usize,
    ) -> Vec<(String, Vec<usize>)> {
        game.npcs
            .iter_mut()
            .skip(first_npc_index)
            .map(|npc| {
                let until = npc.route.end_distance + 2.2 * npc.route.graph.loop_len;
                npc.route.extend_until(until, &mut npc.rng);
                let edges = npc
                    .route
                    .edges
                    .iter()
                    .map(|route_edge| route_edge.graph_edge_index)
                    .collect();
                (npc.name.clone(), edges)
            })
            .collect()
    }

    fn set_branch_fork_weight(config: &mut SpeederRaceStageConfig, weight: u32) {
        for npc in config
            .npcs
            .iter_mut()
            .filter(|npc| npc.fork_group.is_some())
        {
            for fork in &mut npc.forks {
                if (fork.from, fork.to) == (FORK_START, BRANCH_MIDDLE) {
                    fork.weight = weight;
                }
            }
        }
    }

    // The test course is a rounded rectangle. The start grid's lead-in runs along the straight the loop
    // starts on, and a branch leaves the opposite straight and joins it again further on
    const TEST_COURSE_NAME: &str = "test_course";
    const START_GRID: u32 = 1;
    const LOOP_START: u32 = 2;
    const FORK_START: u32 = 7;
    const FORK_END: u32 = 8;
    const BRANCH_MIDDLE: u32 = 13;
    const FIRST_GROUPED_NPC: usize = 2;
    const ROAD_WIDTH: f32 = 24.0;
    const BRANCH_WIDTH: f32 = 16.0;
    const GATE_HALF_WIDTH: f32 = 15.0;
    const START_Z: f32 = 180.0;
    const START_GRID_SLOTS: usize = 8;
    const START_GRID_COLUMN_OFFSET: f32 = 4.0;
    const START_GRID_FRONT_GAP: f32 = 10.0;
    const START_GRID_SLOT_SPACING: f32 = 9.0;
    const MAIN_FORK_WEIGHT: u32 = 3;
    const BRANCH_FORK_WEIGHT: u32 = 1;
    const BRANCH_FORK_DETOUR_MILLIS: u32 = 1000;

    fn test_course_graph() -> SpeederRaceRacingGraphData {
        use std::f32::consts::{FRAC_PI_2, PI};

        let point = |id, x, z, yaw_radians, width| SpeederRaceRacingGraphPoint {
            id,
            x,
            y: 0.0,
            z,
            yaw: Angle::Radians(yaw_radians),
            width,
        };
        let loop_points = [
            point(LOOP_START, 0.0, 200.0, 0.0, ROAD_WIDTH),
            point(3, 0.0, 600.0, 0.0, ROAD_WIDTH),
            point(4, 60.0, 660.0, FRAC_PI_2, ROAD_WIDTH),
            point(5, 300.0, 660.0, FRAC_PI_2, ROAD_WIDTH),
            point(6, 360.0, 600.0, PI, ROAD_WIDTH),
            point(FORK_START, 360.0, 450.0, PI, ROAD_WIDTH),
            point(FORK_END, 360.0, 150.0, PI, ROAD_WIDTH),
            point(9, 360.0, 0.0, PI, ROAD_WIDTH),
            point(10, 300.0, -60.0, -FRAC_PI_2, ROAD_WIDTH),
            point(11, 60.0, -60.0, -FRAC_PI_2, ROAD_WIDTH),
            point(12, 0.0, 0.0, 0.0, ROAD_WIDTH),
        ];

        let loop_ids: Vec<u32> = loop_points.iter().map(|point| point.id).collect();
        let mut edges = vec![[START_GRID, LOOP_START]];
        edges.extend(
            loop_ids
                .iter()
                .zip(loop_ids.iter().cycle().skip(1))
                .map(|(from_id, to_id)| [*from_id, *to_id]),
        );
        edges.extend([[FORK_START, BRANCH_MIDDLE], [BRANCH_MIDDLE, FORK_END]]);

        let mut points = vec![
            point(START_GRID, 0.0, 100.0, 0.0, ROAD_WIDTH),
            point(BRANCH_MIDDLE, 400.0, 300.0, PI, BRANCH_WIDTH),
        ];
        points.extend(loop_points);

        SpeederRaceRacingGraphData {
            points,
            edges,
            start_grid: START_GRID,
            loop_start: LOOP_START,
        }
    }

    fn test_course_npcs() -> Vec<SpeederRaceNpcConfig> {
        let fork = |to, weight, laps: Option<Vec<u32>>, detour_millis| SpeederRaceNpcFork {
            from: FORK_START,
            to,
            weight,
            laps,
            detour_millis,
        };
        let npc = |name_id,
                   pace,
                   speeder_item_guid,
                   forks: Vec<SpeederRaceNpcFork>,
                   fork_group: Option<u32>| SpeederRaceNpcConfig {
            name_id,
            pace,
            speeder_item_guid,
            rider_model_id: None,
            forks,
            fork_group,
        };
        let main_only = || vec![fork(FORK_END, 1, None, 0)];
        let main_or_branch = || {
            vec![
                fork(FORK_END, MAIN_FORK_WEIGHT, None, 0),
                fork(
                    BRANCH_MIDDLE,
                    BRANCH_FORK_WEIGHT,
                    None,
                    BRANCH_FORK_DETOUR_MILLIS,
                ),
            ]
        };

        vec![
            npc(1, 0.96, 654, main_only(), None),
            npc(
                2,
                0.95,
                650,
                vec![
                    fork(BRANCH_MIDDLE, 1, Some(vec![1]), 0),
                    fork(FORK_END, 1, Some(vec![2]), 0),
                ],
                None,
            ),
            npc(3, 0.93, 645, main_or_branch(), Some(1)),
            npc(4, 0.92, 647, main_or_branch(), Some(1)),
            npc(5, 0.91, 649, main_or_branch(), Some(2)),
            npc(6, 0.9, 643, main_or_branch(), Some(2)),
        ]
    }

    fn lay_test_course(config: &mut SpeederRaceStageConfig) {
        let across_x = |x: f32, z: f32| SpeederRaceGate {
            start: Vec2::new(x - GATE_HALF_WIDTH, z),
            end: Vec2::new(x + GATE_HALF_WIDTH, z),
        };
        let across_z = |x: f32, z: f32| SpeederRaceGate {
            start: Vec2::new(x, z - GATE_HALF_WIDTH),
            end: Vec2::new(x, z + GATE_HALF_WIDTH),
        };
        let pad = |x: f32, z: f32, slows_down: bool| SpeederRaceBoostPadConfig {
            name: format!("pad_{x}_{z}"),
            pos: Pos3 { x, y: 0.0, z },
            slows_down,
            up: None,
        };

        config.racing_graph_name = TEST_COURSE_NAME.to_string();
        config.track_bvh_name = None;
        config.start_pos = Pos3 {
            x: 0.0,
            y: 0.0,
            z: START_Z,
        };
        config.start_rot = Pos3 {
            x: 0.0,
            y: 0.0,
            z: 1.0,
        };
        config.start_grid = (0..START_GRID_SLOTS)
            .map(|slot| Pos3 {
                x: match slot % 2 {
                    0 => -START_GRID_COLUMN_OFFSET,
                    _ => START_GRID_COLUMN_OFFSET,
                },
                y: 0.0,
                z: START_GRID_FRONT_GAP + START_GRID_SLOT_SPACING * slot as f32,
            })
            .collect();

        // Finish line is just before the loop's start, so start grid is behind it
        config.gates = vec![
            across_x(0.0, 450.0),
            across_z(180.0, 660.0),
            across_x(360.0, 75.0),
            across_z(180.0, -60.0),
            across_x(0.0, 190.0),
        ];
        config.npcs = test_course_npcs();

        let packet_config = &mut config.packet_config;
        packet_config.boost_pads = vec![
            pad(2.0, 380.0, false),
            pad(-2.0, 520.0, false),
            pad(180.0, 664.0, false),
            pad(360.0, 60.0, false),
            pad(180.0, -56.0, true),
        ];
        packet_config.force_triggers.clear();
        packet_config.scripts.clear();
        packet_config.countdown_script_name = None;
        packet_config.script_actors.clear();
        packet_config.script_effects.clear();
        packet_config.script_triggers.clear();
    }

    fn test_race_game() -> SpeederRaceGame {
        test_race_game_with(&[TEST_PLAYER])
    }

    fn test_race_game_with(members: &[u32]) -> SpeederRaceGame {
        test_race_game_seeded(members, test_rng())
    }

    fn test_race_game_seeded(members: &[u32], rng: SmallRng) -> SpeederRaceGame {
        test_race_game_tweaked(members, rng, |_| {})
    }

    fn test_race_game_tweaked(
        members: &[u32],
        rng: SmallRng,
        tweak: impl FnOnce(&mut SpeederRaceStageConfig),
    ) -> SpeederRaceGame {
        test_race_game_on_graph(members, rng, test_course_graph(), tweak)
    }

    fn test_race_game_on_graph(
        members: &[u32],
        rng: SmallRng,
        graph_data: SpeederRaceRacingGraphData,
        tweak: impl FnOnce(&mut SpeederRaceStageConfig),
    ) -> SpeederRaceGame {
        let mut config = (*real_stage_config()).clone();
        lay_test_course(&mut config);
        tweak(&mut config);
        config
            .check()
            .expect("the test course should pass the config checks");

        graph_data
            .validate(TEST_COURSE_NAME)
            .expect("the test course's graph should be valid");
        let graphs = HashMap::from([(TEST_COURSE_NAME.to_string(), Arc::new(graph_data))]);
        let course = config
            .load_course(STAGE_GUID, &graphs, &HashMap::new())
            .expect("the test course should be usable");

        SpeederRaceGame::new_with_rng(
            Arc::new(config),
            members,
            vec![String::new(); members.len()],
            test_group(),
            course,
            None,
            rng,
        )
    }

    fn grouped_npc_edges(seed: u64, branch_weight: u32) -> Vec<(String, Vec<usize>)> {
        let mut game =
            test_race_game_tweaked(&[TEST_PLAYER], SmallRng::seed_from_u64(seed), |config| {
                set_branch_fork_weight(config, branch_weight)
            });
        npc_route_edges(&mut game, FIRST_GROUPED_NPC)
    }

    #[test]
    fn test_pos_tree_finds_nearest_from_far_away() {
        let tree = SpeederRacePosTree::new(&[[0.0, 0.0], [-10.0, 0.0]]);
        for step in 0..400 {
            let pos = [300_000.0, step as f32 * 10.0];
            assert!(
                tree.nearest_indices(pos).contains(&0),
                "nothing near {pos:?}"
            );
        }
    }

    #[test]
    fn test_pos_tree_agrees_with_checking_every_pos() {
        let mut rng = test_rng();
        // A coarse grid where many positions share coordinates or coincide
        let mut grid_pos = || [0.0; 2].map(|_| f32::from(rng.gen_range(-20i8..=20)) * 3.0);
        let positions: Vec<[f32; 2]> = (0..2000).map(|_| grid_pos()).collect();
        let tree = SpeederRacePosTree::new(&positions);

        for _ in 0..500 {
            let pos = grid_pos().map(|axis| axis + 1.5);
            let distances: Vec<f32> = positions
                .iter()
                .map(|other| Vec2::from(*other).distance(Vec2::from(pos)))
                .collect();
            let nearest = distances.iter().copied().fold(f32::INFINITY, f32::min);
            let found = tree.nearest_indices(pos);
            let found_within = tree.indices_within(pos, 10.0);
            for (index, distance) in distances.iter().enumerate() {
                assert!(
                    *distance > nearest || found.contains(&index),
                    "{pos:?} {index}"
                );
                assert!(
                    *distance > 10.0 || found_within.contains(&index),
                    "{pos:?} {index}"
                );
            }
        }
    }

    #[test]
    fn test_laps_need_every_gate_in_order() {
        let gates = [test_gate(1.0), test_gate(2.0), test_gate(3.0)];
        let time = Duration::from_secs(1);

        let mut skipped = SpeederRaceProgress::default();
        skipped.update_lap_progress(&gates, point(0.0), point(1.5), time, Duration::ZERO);
        skipped.update_lap_progress(&gates, point(2.5), point(3.5), time, Duration::ZERO);
        assert_eq!(skipped.laps, 0);
        assert_eq!(skipped.next_gate_index, 1);

        let mut full = SpeederRaceProgress::default();
        assert!(full.update_lap_progress(&gates, point(0.0), point(3.5), time, Duration::ZERO));
        assert_eq!(full.laps, 1);
    }

    #[test]
    fn test_impossible_lap_is_not_counted() {
        let gates = [test_gate(1.0), test_gate(2.0), test_gate(3.0)];
        let fast = Duration::from_secs(1);
        let slow = Duration::from_secs(60);
        let minimum = Duration::from_secs(30);

        let mut progress = SpeederRaceProgress::default();
        assert!(!progress.update_lap_progress(&gates, point(0.0), point(3.5), fast, minimum));
        assert_eq!(progress.laps, 0);
        assert!(progress.update_lap_progress(&gates, point(2.5), point(3.5), slow, minimum));
        assert_eq!(progress.laps, 1);
    }

    #[test]
    fn test_motion_is_timed_by_the_clients_clock() {
        const SPEED: f32 = 40.0;
        let (mut game, pos) = racing_game_on_the_road();
        let start = Instant::now();
        game.race_clock = MinigameStopwatch::new(Some(start));

        for step in 0..=60u64 {
            let sent_millis = step * 25;
            let arrived_millis = (sent_millis + 50).div_ceil(200) * 200;
            let offset = Vec3::X * SPEED * sent_millis as f32 / 1000.0;
            let mut update = update(pos + offset, Vec3::X, vec![]);
            update.uptime_millis = 1000 + sent_millis;
            let arrived = start + Duration::from_millis(arrived_millis);
            game.speeder_moved(TEST_PLAYER, update, arrived).unwrap();
        }

        let speed = game.player_states[0].body.expect("a body").speed.length();
        assert!((speed - SPEED).abs() < 1.0, "{speed}");
    }

    #[test]
    fn test_boost_pad_never_shortens_npc_boost() {
        let game = test_race_game();
        let physics = &game.config.speeder.physics;
        let mut boost = SpeederRaceBoost::default();
        let mut longest_seconds: f32 = 0.0;

        for _ in 0..game.config.rules.max_chain_step {
            boost.touch_pad(physics, &game.config.rules, false);
            assert!(boost.remaining_seconds >= longest_seconds);
            longest_seconds = boost.remaining_seconds;
        }
    }

    #[test]
    fn test_slowdown_pad_shares_npc_boost_timer() {
        let game = test_race_game();
        let (physics, rules) = (&game.config.speeder.physics, &game.config.rules);
        let mut boost = SpeederRaceBoost::default();

        boost.touch_pad(physics, rules, false);
        let boosted = boost.clone();
        boost.touch_pad(physics, rules, true);

        assert_eq!(boost.chain_step, boosted.chain_step);
        assert!(boost.remaining_seconds >= boosted.remaining_seconds);
        assert_eq!(boost.boost_acceleration, boosted.boost_acceleration);
        assert!(boost.speed_factor() < boosted.speed_factor());

        while boost.is_pad_effect_running() {
            boost.tick();
        }
        assert_eq!(boost.speed_factor(), 1.0);
        boost.touch_pad(physics, rules, false);
        assert_eq!(boost.chain_step, boosted.chain_step + 1);
    }

    #[test]
    fn test_super_boost_outlasts_other_pads() {
        let game = test_race_game();
        let (physics, rules) = (&game.config.speeder.physics, &game.config.rules);
        let mut boost = SpeederRaceBoost::default();
        for _ in 0..rules.max_chain_step {
            boost.touch_pad(physics, rules, false);
        }
        assert!(boost.is_super_boost);
        let super_boost = boost.clone();

        for slows_down in [false, true] {
            boost.touch_pad(physics, rules, slows_down);
            assert_eq!(boost.chain_step, 1);
            assert_eq!(boost.remaining_seconds, super_boost.remaining_seconds);
            assert_eq!(boost.speed_factor(), super_boost.speed_factor());
        }
    }

    #[test]
    fn test_motion_is_measured_over_window() {
        let mut meter = SpeederRacePlayerMotionMeter::default();
        let limits = SpeederRaceLimitsConfig::default();
        let start = Duration::from_secs(1);
        let step = Duration::from_millis(6);
        let (forward_speed, angular_speed) = (20.0, 1.0);
        let mut measured = SpeederRaceMotion::default();

        for update_index in 0..40u32 {
            let seconds = (step * update_index).as_secs_f32();
            let late = if update_index % 5 == 0 {
                Duration::from_millis(1)
            } else {
                Duration::ZERO
            };
            measured = meter.measure(
                start + step * update_index + late,
                Vec2::new(0.0, forward_speed * seconds),
                angular_speed * seconds,
                &limits,
            );
        }

        assert!(
            (measured.speed.y - forward_speed).abs() < forward_speed * 0.1,
            "{measured:?}"
        );
        assert!(
            (measured.angular_speed - angular_speed).abs() < 0.2,
            "{measured:?}"
        );

        meter.clear();
        assert_eq!(
            meter.measure(start, Vec2::ZERO, 0.0, &limits),
            SpeederRaceMotion::default()
        );
        let measured = meter.measure(
            start + Duration::from_millis(limits.measure_window_millis.into()),
            Vec2::ZERO,
            TAU - 0.01,
            &limits,
        );
        assert!(measured.angular_speed.abs() < 0.5, "{measured:?}");
    }

    #[test]
    fn test_places_by_finish() {
        let finishes = [120.0, f32::INFINITY, 100.0, 110.0];
        assert_eq!(places_from_finish_times(&finishes), vec![2, 3, 0, 1]);
    }

    #[test]
    fn test_racing_graph_repeated_point_is_refused() {
        assert!(graph_data("1, 2, 3", "[[1, 2], [2, 3], [3, 1]]")
            .validate("test")
            .is_ok());

        let error = graph_data("1, 2, 2", "[[1, 2], [2, 1]]").validate("test");
        assert!(
            matches!(&error, Err(ConfigError::ConstraintViolated(message)) if message.contains("id 2")),
            "{error:?}"
        );
    }

    #[test]
    fn test_racing_graph_point_that_is_not_finite_is_refused() {
        let mut data = graph_data("1, 2, 3", "[[1, 2], [2, 3], [3, 1]]");
        data.points[1].y = f32::NAN;
        let error = data.validate("test");
        assert!(
            matches!(&error, Err(ConfigError::ConstraintViolated(message)) if message.contains("point 2")),
            "{error:?}"
        );
    }

    #[test]
    fn test_racing_graph_missing_point_is_refused() {
        let edge_error = graph_data("1, 2", "[[1, 2], [2, 9]]").validate("test");
        assert!(
            matches!(&edge_error, Err(ConfigError::ConstraintViolated(message)) if message.contains("point 9")),
            "{edge_error:?}"
        );

        let loop_start_error = graph_data("1, 3", "[[1, 3], [3, 1]]").validate("test");
        assert!(
            matches!(&loop_start_error, Err(ConfigError::ConstraintViolated(message)) if message.contains("point 2")),
            "{loop_start_error:?}"
        );
    }

    #[test]
    fn test_start_grid_assignment() {
        const START_GRID_COLUMNS: usize = 2;
        let start_grid_len = 8;
        assert_eq!(
            assign_start_grid_slots(start_grid_len, 1, START_GRID_COLUMNS),
            SpeederRaceStartGridSlots {
                player_slots: vec![7],
                npc_slots: vec![0, 2, 4, 6, 1, 3, 5],
            }
        );
        assert_eq!(
            assign_start_grid_slots(start_grid_len, 2, START_GRID_COLUMNS),
            SpeederRaceStartGridSlots {
                player_slots: vec![7, 5],
                npc_slots: vec![0, 2, 4, 6, 1, 3],
            }
        );
        assert_eq!(
            assign_start_grid_slots(start_grid_len, 4, START_GRID_COLUMNS),
            SpeederRaceStartGridSlots {
                player_slots: vec![7, 5, 3, 1],
                npc_slots: vec![0, 2, 4, 6],
            }
        );
    }

    #[test]
    fn test_relayed_orientation_is_orthonormal() {
        let orientation_of = |forward: Vec3, up: Vec3, steering: f32| {
            let mut game = test_race_game();
            let mut update = update(Vec3::ZERO, forward, vec![]);
            update.forward = Pos3::from(forward);
            update.up = Pos3::from(up);
            update.steering = steering;

            game.speeder_moved(TEST_PLAYER, update, Instant::now())
                .unwrap();
            let sent = game.player_states[0]
                .pending_update
                .clone()
                .expect("a plausible update is kept");
            (Vec3::from(sent.forward), Vec3::from(sent.up), sent.steering)
        };

        for (forward, up, steering) in [
            (Vec3::ZERO, Vec3::ZERO, 0.0),
            (Vec3::new(2.0, 0.0, 0.0), Vec3::new(2.0, 0.0, 0.0), 2.0),
            (Vec3::new(0.0, 1.5, 1.5), Vec3::new(0.0, 1.5, 1.4), -2.0),
        ] {
            let (forward, up, steering) = orientation_of(forward, up, steering);
            assert!((forward.length() - 1.0).abs() < 1e-5, "{forward}");
            assert!((up.length() - 1.0).abs() < 1e-5, "{up}");
            assert!(forward.dot(up).abs() < 1e-5, "{forward} {up}");
            assert!((-1.0..=1.0).contains(&steering), "{steering}");
        }

        let (forward, up, steering) = orientation_of(Vec3::Z, Vec3::Y, 0.5);
        assert!((forward - Vec3::Z).length() < 1e-5 && (up - Vec3::Y).length() < 1e-5);
        assert_eq!(steering, 0.5);
    }

    #[test]
    fn test_non_finite_update_is_dropped() {
        let mut game = test_race_game();
        let update = || update(Vec3::ZERO, Vec3::Z, vec![contact(7, 0.1, false)]);

        let changes: [fn(&mut SpeederRaceClientUpdateSpeeder); 5] = [
            |update| update.up.y = f32::NAN,
            |update| update.boost_timer_seconds = f32::INFINITY,
            |update| update.current_speed_cap_kmh = f32::NAN,
            |update| update.collisions[0].remaining_lifetime_seconds = f32::NAN,
            |update| update.collisions[0].closing_speed = f32::INFINITY,
        ];
        for change in changes {
            let mut bad = update();
            change(&mut bad);
            game.speeder_moved(TEST_PLAYER, bad, Instant::now())
                .unwrap();
            assert!(game.player_states[0].pending_update.is_none());
            assert!(game.player_states[0]
                .remaining_contact_seconds_by_guid
                .is_empty());
        }

        game.speeder_moved(TEST_PLAYER, update(), Instant::now())
            .unwrap();
        assert!(game.player_states[0].pending_update.is_some());
    }

    #[test]
    fn test_absurd_update_is_dropped() {
        let mut game = test_race_game();
        let update = || update(Vec3::ZERO, Vec3::Z, vec![contact(7, 0.1, false)]);

        let changes: [fn(&mut SpeederRaceClientUpdateSpeeder); 7] = [
            |update| update.speed.x = -1e30,
            |update| update.pos.y = 2e5,
            |update| update.angular_speed.y = 3e38,
            |update| update.steering = 1e38,
            |update| update.collisions[0].summed_impulse = 1e30,
            |update| update.collisions[0].remaining_lifetime_seconds = 1e9,
            |update| update.forward.x = 50.0,
        ];
        for change in changes {
            let mut bad = update();
            change(&mut bad);
            game.speeder_moved(TEST_PLAYER, bad, Instant::now())
                .unwrap();
            assert!(game.player_states[0].pending_update.is_none());
        }

        let mut fast = update();
        fast.speed.z = 150.0;
        fast.angular_speed.y = 5.0;
        game.speeder_moved(TEST_PLAYER, fast, Instant::now())
            .unwrap();
        assert!(game.player_states[0].pending_update.is_some());
    }

    #[test]
    fn test_npc_rejects_absurd_hit() {
        let mut game = test_race_game();
        let mass = game.config.speeder.physics.mass;
        let driver = game.config.npc_driver.clone();
        let npc = &mut game.npcs[0];

        let body_of = |npc: &SpeederRaceNpcRacer| {
            npc.free_body
                .as_ref()
                .map(|body| (body.speed, body.angular_speed))
        };
        let before = body_of(npc);
        npc.apply_impulse(Vec2::new(f32::NAN, 0.0), 0.0, mass, &driver);
        npc.apply_impulse(Vec2::ZERO, f32::INFINITY, mass, &driver);
        assert_eq!(body_of(npc), before);

        npc.apply_impulse(Vec2::new(1e30, 1e30), 1e30, mass, &driver);
        let body = npc.free_body.as_ref().expect("a finite hit is applied");
        assert!(body.speed.length() <= driver.max_speed * 1.001);
        assert!(body.angular_speed.abs() <= driver.max_angular_speed.to_radians());

        let limit = npc.route.speed_limit(0.0, &driver, f32::MAX);
        assert!(limit.is_finite());
        let limit = npc.route.speed_limit(0.0, &driver, f32::INFINITY);
        assert!(limit.is_finite());
    }

    #[test]
    fn test_late_clients_ready_sends_riders_once() {
        let mut game = test_race_game_with(&[TEST_PLAYER, TEST_PLAYER + 1]);
        let now = Instant::now();
        let ready = SpeederRaceClientState::ClientsReady as u32;
        let state = |game: &SpeederRaceGame| game.player_states[0].server_state;

        for player_state in &mut game.player_states {
            player_state.server_state = SpeederRaceServerState::Countdown;
        }

        let late = game.state_changed(TEST_PLAYER, ready, now).unwrap();
        assert_eq!(late.len(), 1);
        assert_eq!(state(&game), SpeederRaceServerState::Countdown);
        assert!(game
            .state_changed(TEST_PLAYER, ready, now)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn test_place_credits() {
        let credits_of_place = |place: u32, finished: bool| {
            let mut game = test_race_game();
            game.phase = SpeederRacePhase::Racing;
            let racers = game.player_states.len() + game.npcs.len();
            for (npc_index, npc) in game.npcs.iter_mut().enumerate() {
                npc.progress.status = SpeederRaceFinishStatus::Finished(Duration::from_secs(
                    if (npc_index as u32) < place { 10 } else { 100 },
                ));
            }

            assert!(racers > place as usize);
            game.player_states[0].progress.status = match finished {
                true => SpeederRaceFinishStatus::Finished(Duration::from_secs(50)),
                false => SpeederRaceFinishStatus::DidNotFinish,
            };

            let mut status = status_of(&game);
            game.remove_player(TEST_PLAYER, &mut status).unwrap();
            status.reward_credits
        };

        assert_eq!(credits_of_place(0, true), Some(200));
        assert_eq!(credits_of_place(1, true), Some(175));
        assert_eq!(credits_of_place(2, true), Some(150));
        assert_eq!(credits_of_place(3, true), Some(0));
        assert_eq!(credits_of_place(0, false), Some(0));
    }

    #[test]
    fn test_only_owned_speeders_are_listed_and_picked() {
        let mut game = test_race_game();
        let guids = game.config.speeder_item_guids();
        let (owned, unowned) = (guids[1], guids[0]);

        let listed = |game: &SpeederRaceGame| -> usize {
            let packet = game.owned_speeder_list_packet(0);
            guids
                .iter()
                .filter(|guid| {
                    packet
                        .windows(4)
                        .any(|window| window == guid.to_le_bytes().as_slice())
                })
                .count()
        };

        assert_eq!(listed(&game), 0);
        assert!(game.select_speeder(TEST_PLAYER, owned).is_err());

        game.set_owned_speeders(&[vec![owned, i32::MAX]]);
        assert_eq!(listed(&game), 1);
        assert!(game.select_speeder(TEST_PLAYER, unowned).is_err());
        assert!(!game.select_speeder(TEST_PLAYER, owned).unwrap().is_empty());
        assert_eq!(game.player_states[0].speeder_choice_index, Some(1));
    }

    fn segment_progress_len(lap: &SpeederRaceLapMetrics, segment_index: usize) -> f32 {
        let end = lap.segment_start_progress.get(segment_index + 1);
        end.copied().unwrap_or(lap.lap_progress) - lap.segment_start_progress[segment_index]
    }

    fn racing_game_on_the_road() -> (SpeederRaceGame, Vec3) {
        let mut game = test_race_game();
        game.phase = SpeederRacePhase::Racing;
        game.race_clock = MinigameStopwatch::new(Some(Instant::now()));

        let graph = game.course.graph.clone();
        let target = segment_progress_len(&game.course.lap_metrics, 0) * 0.5;
        let find_gap = |sample: &SpeederRaceRoadLineSample| {
            sample
                .progress
                .map_or(f32::INFINITY, |progress| (progress.value - target).abs())
        };
        let sample = graph
            .edges
            .iter()
            .flat_map(|edge| &edge.samples)
            .min_by(|first, second| find_gap(first).total_cmp(&find_gap(second)))
            .expect("the track should have a sample there");
        let pos = sample.pos + Vec3::Y * game.config.npc_driver.rest_height;
        (game, pos)
    }

    fn drive_updates(
        game: &mut SpeederRaceGame,
        pos: Vec3,
        start: Instant,
        seconds: f32,
        change: fn(&mut SpeederRaceClientUpdateSpeeder),
    ) -> Instant {
        let step = Duration::from_millis(100);
        let mut now = start;

        for _ in 0..(seconds * 10.0) as usize {
            now += step;
            let mut update = update(pos, Vec3::Z, vec![]);
            update.uptime_millis = game.race_clock.elapsed(now).as_millis() as u64;
            change(&mut update);
            game.speeder_moved(TEST_PLAYER, update, now).unwrap();
        }

        now
    }

    #[test]
    fn test_idle_racer_is_not_reset() {
        let (mut game, pos) = racing_game_on_the_road();
        let end = drive_updates(&mut game, pos, Instant::now(), 30.0, |_| {});
        assert!(game.player_states[0].reset_watch.last_reset.is_none());
        drive_updates(&mut game, pos, end, 30.0, |update| {
            update.is_throttle_pressed = true;
            update.is_brake_pressed = true;
        });
        assert!(game.player_states[0].reset_watch.last_reset.is_none());
    }

    #[test]
    fn test_stuck_racer_is_reset_behind() {
        let (mut game, pos) = racing_game_on_the_road();
        let start = Instant::now();
        let end = drive_updates(&mut game, pos, start, 4.0, |update| {
            update.is_throttle_pressed = true
        });
        assert!(
            game.player_states[0].reset_watch.last_reset.is_none(),
            "5 s have not passed"
        );

        let end = drive_updates(&mut game, pos, end, 1.2, |update| {
            update.is_throttle_pressed = true
        });
        assert!(game.player_states[0].reset_watch.last_reset.is_some());
        assert!(game.player_states[0].last_pos.is_some());
        assert!(game.player_states[0].last_pos_sent_at.is_some());
        assert!(game.player_states[0].pending_update.is_none());

        let target = game.reset_target(0, pos, 20.0).expect("a place to go").pos;
        let gap = horizontal(target - pos).length();
        assert!((10.0..30.0).contains(&gap), "{gap}");

        let distance = |at: Vec3| game.race_progress(&game.player_states[0].progress, Some(at));
        assert!(distance(target) < distance(pos));

        let since_reset = |game: &SpeederRaceGame, now: Instant| {
            game.player_states[0]
                .reset_watch
                .last_reset
                .as_ref()
                .map(|reset_time| reset_time.elapsed(now))
        };
        let end = drive_updates(&mut game, pos, end, 5.0, |update| {
            update.is_throttle_pressed = true
        });
        assert!(since_reset(&game, end).is_some_and(|since| since >= Duration::from_secs(5)));
        let end = drive_updates(&mut game, pos, end, 6.0, |update| {
            update.is_throttle_pressed = true
        });
        assert!(since_reset(&game, end).is_some_and(|since| since < Duration::from_secs(6)));
    }

    #[test]
    fn test_racer_with_dropped_updates_is_reset_to_last_accepted_pos() {
        let (mut game, pos) = racing_game_on_the_road();
        let start = Instant::now();
        let far = pos + Vec3::X * 500.0;
        let end = drive_updates(&mut game, pos, start, 0.1, |_| {});
        let accepted_pos = game.player_states[0].last_pos;
        assert!(accepted_pos.is_some());

        let end = drive_updates(&mut game, far, end, 4.0, |_| {});
        assert!(game.player_states[0].is_dropping_updates);
        assert!(game.player_states[0].reset_watch.last_reset.is_none());

        let mut end = end;
        for _ in 0..100 {
            if game.player_states[0].reset_watch.last_reset.is_some() {
                break;
            }
            end = drive_updates(&mut game, far, end, 0.1, |_| {});
        }
        let player_state = &game.player_states[0];
        assert!(player_state.reset_watch.last_reset.is_some());
        assert!(!player_state.is_dropping_updates);
        let reset_pos = player_state.last_pos.unwrap();
        assert!(reset_pos.distance(accepted_pos.unwrap()) < 30.0);
    }

    #[test]
    fn test_estimated_send_time_ignores_backwards_clock() {
        let mut player_state = test_race_game().player_states.remove(0);
        let sent_at = Duration::from_secs(10);
        player_state.last_pos_sent_at = Some(sent_at);
        player_state.last_pos_uptime_millis = Some(5000);

        let received_at = Duration::from_secs(12);
        assert_eq!(
            player_state.estimate_sent_at(4000, received_at),
            received_at
        );
        assert_eq!(
            player_state.estimate_sent_at(6000, received_at),
            Duration::from_secs(11)
        );
    }

    #[test]
    fn test_stuck_time_follows_send_time() {
        let (mut game, pos) = racing_game_on_the_road();
        let start = Instant::now();
        let send = |game: &mut SpeederRaceGame, uptime_millis: u64, received_at: Instant| {
            let mut update = update(pos, Vec3::Z, vec![]);
            update.is_throttle_pressed = uptime_millis > 0;
            update.uptime_millis = uptime_millis;
            game.speeder_moved(TEST_PLAYER, update, received_at)
                .unwrap();
        };

        send(&mut game, 0, start);
        let arrived = start + Duration::from_secs(6);
        for uptime_millis in (100..=6000).step_by(100) {
            send(&mut game, uptime_millis, arrived);
        }
        assert!(game.player_states[0].reset_watch.last_reset.is_some());
    }

    #[test]
    fn test_flipped_or_fallen_racer_is_reset() {
        let (mut game, pos) = racing_game_on_the_road();
        drive_updates(&mut game, pos, Instant::now(), 4.0, |update| {
            update.up.y = -1.0
        });
        assert!(game.player_states[0].reset_watch.last_reset.is_some());

        let (mut game, pos) = racing_game_on_the_road();
        let below = pos - Vec3::Y * 60.0;
        drive_updates(&mut game, below, Instant::now(), 3.0, |_| {});
        assert!(game.player_states[0].reset_watch.last_reset.is_some());
    }

    #[test]
    fn test_update_too_far_away_is_dropped() {
        let (mut game, pos) = racing_game_on_the_road();
        let now = Instant::now();
        let update = |at: Vec3| update(at, Vec3::Z, vec![]);

        game.speeder_moved(TEST_PLAYER, update(pos), now).unwrap();
        let first_pos = game.player_states[0]
            .last_pos
            .map(|point| (point.x, point.z));

        let last_pos = |game: &SpeederRaceGame| {
            game.player_states[0]
                .last_pos
                .map(|point| (point.x, point.z))
        };

        let later = now + Duration::from_millis(100);
        game.speeder_moved(TEST_PLAYER, update(pos + Vec3::X * 1000.0), later)
            .unwrap();
        assert_eq!(last_pos(&game), first_pos);

        game.speeder_moved(TEST_PLAYER, update(pos + Vec3::X * 5.0), later)
            .unwrap();
        assert_ne!(last_pos(&game), first_pos);
    }

    #[test]
    fn test_npc_hit_rate_and_size_limits() {
        let mut game = racing_game_on_straight(1);

        let mass = game.config.speeder.physics.mass;
        let npc = &game.npcs[0];
        let (guid, forward) = (npc.guid, npc.forward());
        let npc_right = right_from_yaw(npc.line_yaw_radians);
        let player = npc.pos + forward * HIT_GAP + npc_right * HIT_SIDE_OFFSET;
        let now = Instant::now();

        let mut record = contact(guid, 0.2, false);
        record.summed_impulse = 50_000.0 * mass;
        let before = game.npcs[0].horizontal_speed();
        game.handle_contacts(0, &update(player, forward, vec![record]), now);
        let change = (game.npcs[0].horizontal_speed() - before).length();
        let limit = 2.0 * before.length() + game.config.hits.rider_reset_speed_change;
        assert!(change <= limit * 1.1, "{change} against {limit}");

        let speed = game.npcs[0].forward_speed;
        let again = now + Duration::from_millis(10);
        game.handle_contacts(
            0,
            &update(player, forward, vec![contact(guid, 0.5, false)]),
            again,
        );
        assert_eq!(game.npcs[0].forward_speed, speed);
    }

    #[test]
    fn test_one_update_hits_an_npc_once() {
        let hit_change = |lifetimes: &[f32]| {
            let mut game = racing_game_on_straight(1);

            let mass = game.config.speeder.physics.mass;
            let npc = &game.npcs[0];
            let (guid, forward) = (npc.guid, npc.forward());
            let npc_right = right_from_yaw(npc.line_yaw_radians);
            let player = npc.pos + forward * HIT_GAP + npc_right * HIT_SIDE_OFFSET;

            let records = lifetimes
                .iter()
                .map(|lifetime| {
                    let mut record = contact(guid, *lifetime, false);
                    record.summed_impulse = 1000.0 * mass;
                    record
                })
                .collect();
            let before = game.npcs[0].horizontal_speed();
            game.handle_contacts(0, &update(player, forward, records), Instant::now());
            (game.npcs[0].horizontal_speed() - before).length()
        };

        let single = hit_change(&[0.2]);
        assert!(single > 0.0, "the record should hit the NPC");
        assert_eq!(hit_change(&[0.2, 0.3, 0.4, 0.5]), single);
    }

    #[test]
    fn test_continued_contact_keeps_hitting_npc() {
        let mut game = racing_game_on_straight(1);

        let mass = game.config.speeder.physics.mass;
        let npc = &game.npcs[0];
        let (guid, forward) = (npc.guid, npc.forward());
        let npc_right = right_from_yaw(npc.line_yaw_radians);
        let player = npc.pos + forward * HIT_GAP + npc_right * HIT_SIDE_OFFSET;
        let start = Instant::now();

        // Client replaces a contact that lasts with a new one when the old one runs out
        for contact_index in 0..3 {
            let now = start + Duration::from_secs_f32(CONTACT_LIFETIME_SECONDS) * contact_index;
            let mut record = contact(guid, CONTACT_LIFETIME_SECONDS, false);
            record.summed_impulse = 1000.0 * mass;
            let before = game.npcs[0].horizontal_speed();
            game.handle_contacts(0, &update(player, forward, vec![record]), now);
            assert!(
                game.npcs[0].horizontal_speed() != before,
                "contact {contact_index} should hit the NPC"
            );

            let ending = contact(guid, 0.01, false);
            game.handle_contacts(0, &update(player, forward, vec![ending]), now);
        }
    }

    #[test]
    fn test_forged_speed_does_not_enlarge_hit() {
        let hit_change = |claimed: Vec3| {
            let mut game = racing_game_on_straight(1);

            let mass = game.config.speeder.physics.mass;
            let npc = &game.npcs[0];
            let (guid, forward) = (npc.guid, npc.forward());
            let npc_right = right_from_yaw(npc.line_yaw_radians);
            let player = npc.pos + forward * HIT_GAP + npc_right * HIT_SIDE_OFFSET;
            // Late enough that an earlier update can be sent before it
            let now = Instant::now() + Duration::from_secs(60);

            let _ = game.speeder_moved(
                TEST_PLAYER,
                update(player, forward, vec![]),
                now - Duration::from_millis(50),
            );

            let mut record = contact(guid, 0.2, false);
            record.summed_impulse = 1000.0 * mass;
            let mut update = update(player, forward, vec![record]);
            update.speed = Pos3::from(claimed);
            let before = game.npcs[0].horizontal_speed();
            game.handle_contacts(0, &update, now);
            (game.npcs[0].horizontal_speed() - before).length()
        };

        let honest = hit_change(Vec3::ZERO);
        let forged = hit_change(-Vec3::Z * 50.0);
        assert!(forged <= honest * 1.1 + 0.01, "{forged} against {honest}");
    }

    #[test]
    fn test_forged_speed_does_not_enlarge_push() {
        let push = |speed_into_npc: f32, angular_speed: f32, gap: Duration| {
            let mut game = racing_game_on_straight(1);

            let npc = &game.npcs[0];
            let forward = npc.forward();
            let player = npc.pos + forward * 0.5;
            let now = Instant::now() + Duration::from_secs(60);

            let _ = game.speeder_moved(TEST_PLAYER, update(player, forward, vec![]), now - gap);

            let mut update = update(player, forward, vec![]);
            update.speed = Pos3::from(-forward * speed_into_npc);
            update.angular_speed = Pos3::from(Vec3::Y * angular_speed);
            let before = game.npcs[0].horizontal_speed();
            game.handle_contacts(0, &update, now);
            assert!(game.player_states[0].body.is_some());
            (game.npcs[0].horizontal_speed() - before).length()
        };

        let measure_window = Duration::from_millis(
            test_race_game()
                .config
                .rules
                .limits
                .measure_window_millis
                .into(),
        );
        let honest = push(0.0, 0.0, measure_window);
        assert!(honest > 0.0, "the speeders overlap, so the NPC is pushed");
        for gap in [
            measure_window,
            Duration::from_millis(5),
            Duration::from_micros(500),
        ] {
            let forged = push(90.0, 50.0, gap);
            assert!(
                forged <= honest * 1.1 + 0.01,
                "{gap:?}: {forged} against {honest}"
            );
        }
    }

    #[test]
    fn test_npc_catch_up_steps() {
        let steps_after = |tick: Duration| {
            let mut game = test_race_game();
            let start = Instant::now();
            game.phase = SpeederRacePhase::Racing;
            game.race_clock = MinigameStopwatch::new(Some(start));
            let factor = game.config.rules.npc_catch_up_factor;
            game.tick_race(start + Duration::from_secs(60), tick);
            (
                game.npc_simulated_time.as_nanos() / PHYSICS_STEP.as_nanos(),
                factor,
            )
        };

        let (short, factor) = steps_after(Duration::from_millis(50));
        let (long, _) = steps_after(Duration::from_millis(200));
        let factor = u128::from(factor);
        assert!((3 * factor..=4 * factor).contains(&short), "{short}");
        assert!((12 * factor..=13 * factor).contains(&long), "{long}");
    }

    #[test]
    fn test_clamp_speed_caps_relayed_speed() {
        let game = test_race_game();
        let limit = game.config.max_speed;
        let vertical =
            game.config.speeder.physics.vertical_speed_cap_kmh / KMH_PER_METERS_PER_SECOND;
        let sent = |speed: Vec3| Vec3::from(clamp_speed(Pos3::from(speed), limit, vertical));

        let up = sent(Vec3::new(3.0, 900.0, 4.0));
        assert!((up.y - vertical).abs() < 1e-3, "{up}");
        assert_eq!((up.x, up.z), (3.0, 4.0));
        assert!(sent(Vec3::new(0.0, -900.0, 0.0)).y <= -vertical + 1e-3);

        let fast = sent(Vec3::new(0.0, vertical, 2.0 * limit));
        assert!((fast.length() - limit).abs() < 1e-3, "{fast}");

        let honest = Vec3::new(3.0, -20.0, 40.0);
        assert_eq!(sent(honest), honest);
    }

    #[test]
    fn test_negative_contact_impulse_is_ignored() {
        let mut game = racing_game_on_straight(1);
        let mass = game.config.speeder.physics.mass;
        let npc = &game.npcs[0];
        let (guid, forward) = (npc.guid, npc.forward());
        let npc_right = right_from_yaw(npc.line_yaw_radians);
        let player = npc.pos + forward * HIT_GAP + npc_right * HIT_SIDE_OFFSET;

        let mut record = contact(guid, 0.2, false);
        record.summed_impulse = -1000.0 * mass;
        game.handle_contacts(0, &update(player, forward, vec![record]), Instant::now());
        assert!(game.npcs[0].last_player_hit.is_none(), "no hit was applied");

        let mut record = contact(guid, 0.5, false);
        record.summed_impulse = 100.0 * mass;
        game.handle_contacts(0, &update(player, forward, vec![record]), Instant::now());
        assert!(game.npcs[0].last_player_hit.is_some());
    }

    #[test]
    fn test_contact_resets_player_and_npc_riders_alike() {
        let mut game = racing_game_on_straight(1);
        let mass = game.config.speeder.physics.mass;
        let reset_after = Duration::from_millis(game.config.hits.rider_reset_millis.into());
        let npc = &game.npcs[0];
        let (guid, forward) = (npc.guid, npc.forward());
        let npc_right = right_from_yaw(npc.line_yaw_radians);
        let player = npc.pos + forward * HIT_GAP + npc_right * HIT_SIDE_OFFSET;
        let start = Instant::now();
        let later = start + reset_after / 2;

        for (now, lifetime_seconds) in [(start, 0.2), (later, 0.5)] {
            let mut record = contact(guid, lifetime_seconds, false);
            record.summed_impulse = 0.1 * mass;
            game.handle_contacts(0, &update(player, forward, vec![record]), now);
        }

        for rider_reset in [
            &game.player_states[0].rider_reset,
            &game.npcs[0].rider_reset,
        ] {
            let remaining = rider_reset.as_ref().unwrap().time_until_next_event(later);
            assert_eq!(remaining, reset_after);
        }
    }

    #[test]
    fn test_pause_stops_timers() {
        let mut game = test_race_game();
        let start = Instant::now();
        let wait = Duration::from_secs(5);
        let countdown = || Some(MinigameCountdown::new_with_event(wait, start));
        let stopwatch = || Some(MinigameStopwatch::new(Some(start)));

        game.player_states[0].rider_reset = countdown();
        game.player_states[0].reset_watch.ignore_until = countdown();
        game.player_states[0].reset_watch.last_reset = stopwatch();
        game.npcs[0].rider_reset = countdown();
        game.npcs[0].last_player_hit = stopwatch();
        game.loading_stopwatch = MinigameStopwatch::new(Some(start));

        game.pause_or_resume(TEST_PLAYER, true, start).unwrap();
        game.pause_or_resume(TEST_PLAYER, true, start + Duration::from_secs(300))
            .unwrap();
        let resume = start + Duration::from_secs(600);
        game.pause_or_resume(TEST_PLAYER, false, resume).unwrap();

        let remaining = |timer: &Option<MinigameCountdown>| {
            timer.as_ref().unwrap().time_until_next_event(resume)
        };
        let elapsed = |timer: &Option<MinigameStopwatch>| timer.as_ref().unwrap().elapsed(resume);
        assert_eq!(remaining(&game.player_states[0].rider_reset), wait);
        assert_eq!(
            remaining(&game.player_states[0].reset_watch.ignore_until),
            wait
        );
        assert_eq!(remaining(&game.npcs[0].rider_reset), wait);
        assert_eq!(
            elapsed(&game.player_states[0].reset_watch.last_reset),
            Duration::ZERO
        );
        assert_eq!(elapsed(&game.npcs[0].last_player_hit), Duration::ZERO);
        assert_eq!(game.loading_stopwatch.elapsed(resume), Duration::ZERO);

        let later = resume + Duration::from_secs(1);
        game.pause_or_resume(TEST_PLAYER, false, later).unwrap();
        let rider_reset = game.player_states[0].rider_reset.as_ref().unwrap();
        assert_eq!(
            rider_reset.time_until_next_event(later),
            wait.saturating_sub(Duration::from_secs(1))
        );
    }

    #[test]
    fn test_teleport_slack_and_boost() {
        let (mut game, pos) = racing_game_on_the_road();
        let slack = game.config.rules.limits.teleport_slack;
        let start = Instant::now();
        let update = |at: Vec3| update(at, Vec3::Z, vec![]);
        game.speeder_moved(TEST_PLAYER, update(pos), start).unwrap();

        for step in 1..=100 {
            let at = pos + Vec3::X * 10.0 * step as f32;
            game.speeder_moved(TEST_PLAYER, update(at), start + Duration::from_millis(step))
                .unwrap();
        }

        let moved_distance = game.player_states[0].last_pos.unwrap().x - pos.x;
        let max_distance = game.config.cruise_speed * 0.1 + slack;
        assert!(
            moved_distance <= max_distance,
            "{moved_distance} against {max_distance}"
        );

        let (mut game, pos) = racing_game_on_the_road();
        let cruise = game.config.cruise_speed;
        let boosted = game.config.boost_speed;
        assert!(boosted > cruise);
        let moved_after = |game: &mut SpeederRaceGame, meters: f32| {
            let start = Instant::now();
            game.speeder_moved(TEST_PLAYER, update(pos), start).unwrap();
            let mut moved = update(pos + Vec3::X * meters);
            moved.uptime_millis = 1000;
            game.speeder_moved(TEST_PLAYER, moved, start + Duration::from_secs(1))
                .unwrap();
            game.player_states[0].last_pos.unwrap().x - pos.x
        };

        let between = cruise + slack + (boosted - cruise) / 2.0;
        assert_eq!(moved_after(&mut game, between), 0.0);

        let (mut game, pos) = racing_game_on_the_road();
        game.player_states[0].boost_believed_during = Some(Duration::ZERO..Duration::from_secs(5));
        let _ = pos;
        assert!(moved_after(&mut game, between) > 0.0);
    }

    // Sends a player driving at cruise speed, one update every 50 ms of the client's clock, all
    // received at once after a second, and returns how far the server let the player move
    fn moved_in_late_batch(uptime_millis_per_update: u64) -> (f32, f32) {
        const UPDATES: u16 = 20;
        let (mut game, pos) = racing_game_on_the_road();
        let spacing = game.config.cruise_speed * 0.05;
        let start = Instant::now();
        game.speeder_moved(TEST_PLAYER, update(pos, Vec3::Z, vec![]), start)
            .unwrap();

        for step in 1..=UPDATES {
            let at = pos + Vec3::X * spacing * f32::from(step);
            let mut update = update(at, Vec3::Z, vec![]);
            update.uptime_millis = uptime_millis_per_update * u64::from(step);
            game.speeder_moved(TEST_PLAYER, update, start + Duration::from_secs(1))
                .unwrap();
        }

        let moved_distance = game.player_states[0].last_pos.unwrap().x - pos.x;
        (moved_distance, spacing * f32::from(UPDATES))
    }

    #[test]
    fn test_updates_arriving_together_are_accepted() {
        let (moved_distance, sent_distance) = moved_in_late_batch(50);
        assert!(
            (moved_distance - sent_distance).abs() < 0.01,
            "{moved_distance} against {sent_distance}"
        );
    }

    #[test]
    fn test_fast_clock_gains_no_time() {
        let (game, _) = racing_game_on_the_road();
        let slack = game.config.rules.limits.teleport_slack;
        let received_at = Duration::from_secs(1);
        let mut player_state = SpeederRacePlayer::new(TEST_PLAYER, String::new(), 0);
        player_state.last_pos_sent_at = Some(Duration::ZERO);
        player_state.last_pos_uptime_millis = Some(0);
        assert_eq!(
            player_state.estimate_sent_at(u64::MAX, received_at),
            received_at
        );

        let (moved_distance, _) = moved_in_late_batch(60_000);
        let max_distance = game.config.cruise_speed + slack;
        assert!(
            moved_distance <= max_distance,
            "{moved_distance} against {max_distance}"
        );
    }

    #[derive(Clone, Copy, Debug)]
    struct PadPass {
        side: f32,
        height: f32,
        speed: f32,
        frame_seconds: f32,
        yaw: f32,
        pitch: f32,
        roll: f32,
    }

    fn frame_steps(frame_seconds: f32) -> Vec<f32> {
        let whole_steps = (frame_seconds * 60.0).trunc() as usize;
        let rest = frame_seconds - whole_steps as f32 * PHYSICS_STEP_SECONDS;
        let mut steps = vec![PHYSICS_STEP_SECONDS; whole_steps];
        match steps.last_mut() {
            Some(last) if rest < 0.004 => *last += rest,
            _ if rest > 0.0 => steps.push(rest),
            _ => {}
        }
        steps
    }

    fn game_with_one_pad() -> (SpeederRaceGame, Vec3) {
        let (mut game, pos) = racing_game_on_the_road();
        let pad = pos + Vec3::Y * 1000.0;
        game.boost_pads = vec![(pad, game.config.rules.pad_radius)];
        game.boost_pad_tree = SpeederRacePosTree::new(&[pad.to_array()]);
        (game, pad)
    }

    fn believes_boost(
        game: &mut SpeederRaceGame,
        update: &SpeederRaceClientUpdateSpeeder,
        update_gap: Option<Duration>,
        sent_at: Duration,
    ) -> bool {
        let player_state = &mut game.player_states[0];
        if player_state.last_pos.is_none() {
            player_state.last_pos = Some(Vec3::from(update.pos));
            player_state.last_pos_sent_at = Some(sent_at);
            player_state.remaining_teleport_slack = game.config.rules.limits.teleport_slack;
        }

        game.credit_boost_pad(0, update, sent_at);
        let is_believed = game.boost_is_believed(0, update, update_gap, sent_at);
        if is_believed {
            let player_state = &mut game.player_states[0];
            player_state.last_pos = Some(Vec3::from(update.pos));
            player_state.last_pos_sent_at = Some(sent_at);
        }
        is_believed
    }

    fn clear_boost_belief(game: &mut SpeederRaceGame) {
        let player_state = &mut game.player_states[0];
        player_state.boost_believed_during = None;
        player_state.last_boost_pad_seen_at = None;
    }

    // Plays the client's side of a straight pass by the pad: the trigger box turned with the body
    // touches the pad when the sphere reaches it at the start of a physics step, that frame's
    // update carries the pulse with the old cap, and the super boost cap follows from the next
    // update. Returns how many updates the server drops for an legitimate touch, or None without one
    fn dropped_boost_updates(
        game: &mut SpeederRaceGame,
        pad: Vec3,
        pass: PadPass,
    ) -> Option<usize> {
        let physics = &game.config.speeder.physics;
        let half_extents = 2.0 * Vec3::from(physics.trigger_box_quarter_size);
        let pad_radius = game.config.rules.pad_radius;
        let top_speed_kmh = physics.top_speed_kmh;
        let super_cap_kmh = 150.0 * KMH_PER_MPH;
        let body = Quat::from_euler(EulerRot::YXZ, pass.yaw, pass.pitch, pass.roll);
        let drawn_lean = Quat::from_axis_angle(body * Vec3::Z, 0.5);
        let path_start = pad - Vec3::new(pass.side, pass.height, 15.0);
        let center_at = |seconds: f32| path_start + Vec3::Z * pass.speed * seconds;
        let touches = |center: Vec3| {
            let local = body.inverse() * (pad - center);
            (local.abs() - half_extents).max(Vec3::ZERO).length() <= pad_radius
        };
        let update_at = |seconds: f32, pulse: bool, cap_kmh: f32| {
            let mut update = update(center_at(seconds), body * Vec3::Z, vec![]);
            update.up = Pos3::from(drawn_lean * (body * Vec3::Y));
            update.speed.z = pass.speed;
            update.boost_pad_pulse = pulse;
            update.current_speed_cap_kmh = cap_kmh;
            update
        };
        let now_at = |seconds: f32| Duration::from_secs_f32(seconds);

        believes_boost(
            game,
            &update_at(0.0, false, top_speed_kmh),
            None,
            now_at(0.0),
        );
        clear_boost_belief(game);

        let steps = frame_steps(pass.frame_seconds);
        let (mut seconds, mut touch_frame, mut touched_at, mut dropped) = (0.0, None, 0.0, 0);
        let mut last_seconds = 0.0;
        for frame in 0.. {
            for step in &steps {
                if touch_frame.is_none() && touches(center_at(seconds)) {
                    (touch_frame, touched_at) = (Some(frame), seconds);
                }
                seconds += step;
            }
            let is_past_pad = center_at(seconds).z > pad.z + 15.0;
            match touch_frame {
                None if is_past_pad => break,
                Some(_) if seconds > touched_at + 1.0 => break,
                _ => {}
            }

            let cap_kmh = match touch_frame {
                Some(touched) if frame > touched => super_cap_kmh,
                _ => top_speed_kmh,
            };
            let update = update_at(seconds, touch_frame == Some(frame), cap_kmh);
            let update_gap = Duration::from_secs_f32(seconds - last_seconds);
            last_seconds = seconds;
            if !believes_boost(game, &update, Some(update_gap), now_at(seconds)) {
                dropped += 1;
            }
        }

        touch_frame.map(|_| dropped)
    }

    const PAD_PASS_POSES: [(f32, f32, f32); 7] = [
        (0.0, 0.0, 0.0),
        (0.3, 0.0, 0.0),
        (-0.3, 0.0, 0.0),
        (0.0, 0.3, 0.0),
        (0.0, -0.3, 0.0),
        (0.0, 0.0, 0.5),
        (0.2, 0.2, 0.4),
    ];

    #[test]
    fn test_boost_pad_corner_touch_is_believed() {
        let (base, pad) = game_with_one_pad();
        let (mut touches, mut failures) = (0, Vec::new());
        for side in (0..=11).map(|step| step as f32 * 0.5) {
            for height in (-5..=5).map(|step| step as f32) {
                for speed in [15.0, 30.0, 43.0, 55.0] {
                    for frame_seconds in [0.002, 0.004, 0.007, 1.0 / 60.0, 1.0 / 30.0, 0.1] {
                        for (yaw, pitch, roll) in PAD_PASS_POSES {
                            let pass = PadPass {
                                side,
                                height,
                                speed,
                                frame_seconds,
                                yaw,
                                pitch,
                                roll,
                            };
                            let mut game = base.clone();
                            match dropped_boost_updates(&mut game, pad, pass) {
                                Some(0) => touches += 1,
                                Some(dropped) => failures.push((pass, dropped)),
                                None => {}
                            }
                        }
                    }
                }
            }
        }

        assert!(touches > 1000, "only {touches} passes touched the pad");
        assert!(
            failures.is_empty(),
            "{} of {} touching passes had updates dropped, such as {:?}",
            failures.len(),
            touches + failures.len(),
            &failures[..failures.len().min(5)]
        );
    }

    #[test]
    fn test_boost_pad_touch_within_a_long_frame_is_believed() {
        let (mut game, pad) = game_with_one_pad();
        let pass = PadPass {
            side: 5.0,
            height: 0.0,
            speed: 55.0,
            frame_seconds: 0.4,
            yaw: 0.0,
            pitch: 0.0,
            roll: 0.0,
        };
        assert_eq!(dropped_boost_updates(&mut game, pad, pass), Some(0));

        for frame_seconds in [1.0, 2.0, 4.0] {
            let (mut game, pad) = game_with_one_pad();
            let pass = PadPass {
                frame_seconds,
                ..pass
            };
            assert_eq!(
                dropped_boost_updates(&mut game, pad, pass),
                Some(0),
                "{frame_seconds} s frames"
            );
        }
    }

    #[test]
    fn test_boost_pad_near_miss_is_not_believed() {
        let (base, pad) = game_with_one_pad();
        let half_extents = 2.0 * Vec3::from(base.config.speeder.physics.trigger_box_quarter_size);
        let miss_distance = base.config.rules.pad_radius + half_extents.length() + 0.05;
        let super_cap_kmh = 150.0 * KMH_PER_MPH;

        for direction in [Vec3::X, Vec3::Y, Vec3::new(1.0, 1.0, 0.0).normalize()] {
            let mut game = base.clone();
            let mut dropped = 0;
            for frame in 0..200 {
                let seconds = frame as f32 * 0.005;
                let along = Vec3::Z * (seconds * 40.0 - 4.0);
                let mut update = update(pad + direction * miss_distance + along, Vec3::Z, vec![]);
                update.speed.z = 40.0;
                update.current_speed_cap_kmh = super_cap_kmh;
                let now = Duration::from_secs_f32(seconds);
                if !believes_boost(&mut game, &update, None, now) {
                    dropped += 1;
                }
            }
            assert_eq!(
                dropped, 200,
                "a pass {miss_distance} m away along {direction}"
            );
        }
    }

    #[test]
    fn test_boost_window_follows_send_time() {
        let (mut game, _) = racing_game_on_the_road();
        let pad = game.boost_pads.first().expect("the track has boost pads").0;
        let sent_at = Duration::from_secs(20);
        let touch = update(pad, Vec3::Z, vec![]);
        let player_state = &mut game.player_states[0];
        player_state.last_pos = Some(pad);
        player_state.last_pos_sent_at = Some(sent_at - Duration::from_millis(100));
        game.credit_boost_pad(0, &touch, sent_at - Duration::from_millis(100));
        game.credit_boost_pad(0, &touch, sent_at);

        let window = Duration::from_secs_f32(game.config.boost_window_seconds);
        assert!(game.is_boosted(0, sent_at + window / 2));
        assert!(!game.is_boosted(0, sent_at + window * 2));
    }

    #[test]
    fn test_boost_pad_touched_early_in_a_long_gap_is_believed() {
        let cruise_to_pad = 0.28;
        for gap in [0.5, 1.0, 2.0, 4.0] {
            let (mut game, pos) = racing_game_on_the_road();
            let (cruise, boosted) = (game.config.cruise_speed, game.config.boost_speed);
            let pad = pos + Vec3::X * 30.0;
            game.boost_pads = vec![(pad, game.config.rules.pad_radius)];
            game.boost_pad_tree = SpeederRacePosTree::new(&[pad.to_array()]);
            let start = Instant::now();
            let send = |game: &mut SpeederRaceGame, seconds: f32, x: f32| {
                let mut update = update(pos + Vec3::X * x, Vec3::X, vec![]);
                update.speed.x = if x == 0.0 { cruise } else { boosted };
                update.current_speed_cap_kmh = update.speed.x * KMH_PER_METERS_PER_SECOND;
                update.uptime_millis = (seconds * 1000.0) as u64;
                game.speeder_moved(
                    TEST_PLAYER,
                    update,
                    start + Duration::from_secs_f32(seconds),
                )
                .unwrap();
                game.player_states[0].last_pos.unwrap().x - pos.x
            };

            send(&mut game, 0.0, 0.0);
            let reached = cruise * cruise_to_pad + boosted * (gap - cruise_to_pad);
            let accepted = send(&mut game, gap, reached);
            assert_eq!(accepted, reached, "a {gap} s gap");
        }
    }

    #[test]
    fn test_pad_does_not_excuse_earlier_dropped_distance() {
        let (mut game, pos) = racing_game_on_the_road();
        let (cruise, boosted) = (game.config.cruise_speed, game.config.boost_speed);
        let pad = pos + Vec3::X * 295.0;
        game.boost_pads = vec![(pad, game.config.rules.pad_radius)];
        game.boost_pad_tree = SpeederRacePosTree::new(&[pad.to_array()]);
        let start = Instant::now();

        for step in 0..=46 {
            let seconds = step as f32 * 0.1;
            let mut update = update(pos + Vec3::X * boosted * seconds, Vec3::X, vec![]);
            update.speed.x = cruise;
            update.current_speed_cap_kmh = cruise * KMH_PER_METERS_PER_SECOND;
            update.uptime_millis = (seconds * 1000.0) as u64;
            game.speeder_moved(
                TEST_PLAYER,
                update,
                start + Duration::from_secs_f32(seconds),
            )
            .unwrap();
        }

        let moved = game.player_states[0].last_pos.unwrap().x - pos.x;
        assert!(moved < 100.0, "{moved} m");
    }

    fn game_with_pad_at(offset: Vec3) -> (SpeederRaceGame, Vec3, Vec3) {
        let (mut game, pos) = racing_game_on_the_road();
        let pad = pos + offset;
        game.boost_pads = vec![(pad, game.config.rules.pad_radius)];
        game.boost_pad_tree = SpeederRacePosTree::new(&[pad.to_array()]);
        (game, pos, pad)
    }

    fn move_to(game: &mut SpeederRaceGame, pos: Vec3, uptime_millis: u64, now: Instant) {
        let mut update = update(pos, Vec3::X, vec![]);
        update.uptime_millis = uptime_millis;
        game.speeder_moved(TEST_PLAYER, update, now).unwrap();
    }

    #[test]
    fn test_teleport_onto_pad_earns_no_boost() {
        let (mut game, pos, pad) = game_with_pad_at(Vec3::X * 295.0);
        let start = Instant::now();
        move_to(&mut game, pos, 0, start);
        move_to(&mut game, pad, 100, start + Duration::from_millis(100));
        move_to(
            &mut game,
            pad + Vec3::X,
            200,
            start + Duration::from_millis(200),
        );

        let sent_at = Duration::from_millis(200);
        assert!(!game.is_boosted(0, sent_at));
        assert!(game.player_states[0].boost_believed_during.is_none());
    }

    #[test]
    fn test_teleport_in_small_steps_earns_no_boost() {
        let (mut game, pos, pad) = game_with_pad_at(Vec3::X * 295.0);
        let start = Instant::now();
        move_to(&mut game, pos, 0, start);

        for step in 1..=60 {
            let at = pos + Vec3::X * 10.0 * step as f32;
            move_to(&mut game, at, step, start + Duration::from_millis(step));
        }
        move_to(&mut game, pad, 100, start + Duration::from_millis(100));
        move_to(
            &mut game,
            pad + Vec3::X,
            101,
            start + Duration::from_millis(101),
        );

        assert!(game.player_states[0].boost_believed_during.is_none());
    }

    #[test]
    fn test_first_racing_updates_earn_no_boost_far_from_the_start() {
        let mut game = test_race_game();
        let now = Instant::now();
        game.start_race(now);
        let grid_pos = game.player_states[0].last_pos.unwrap();
        let pad = grid_pos + Vec3::X * 295.0;
        game.boost_pads = vec![(pad, game.config.rules.pad_radius)];
        game.boost_pad_tree = SpeederRacePosTree::new(&[pad.to_array()]);

        let first = now + Duration::from_millis(100);
        move_to(&mut game, pad - Vec3::X * 5.0, 100, first);
        move_to(
            &mut game,
            pad + Vec3::X * 5.0,
            200,
            first + Duration::from_millis(100),
        );

        assert!(game.player_states[0].boost_believed_during.is_none());
    }

    #[test]
    fn test_pad_between_bundled_updates_earns_boost() {
        let (mut game, pos, _) = game_with_pad_at(Vec3::X * 20.0);
        let start = Instant::now();
        move_to(&mut game, pos, 0, start);
        let arrived = start + Duration::from_millis(300);
        move_to(&mut game, pos + Vec3::X * 12.0, 150, arrived);
        move_to(&mut game, pos + Vec3::X * 24.0, 300, arrived);

        assert!(game.is_boosted(0, Duration::from_millis(300)));
    }

    #[test]
    fn test_boosted_speed_needs_boost_pad() {
        let (mut game, _) = racing_game_on_the_road();
        let top = game.config.speeder.physics.top_speed_kmh / KMH_PER_METERS_PER_SECOND;
        let pad = game.boost_pads.first().expect("the track has boost pads").0;
        let away = pad + Vec3::Y * 15.0;
        let start = Instant::now();

        let mut sent = |at: Vec3, forward_speed: f32, seconds: f32| {
            let mut update = update(at, Vec3::Z, vec![]);
            update.speed.z = forward_speed;
            update.uptime_millis = (seconds * 1000.0) as u64;
            let now = start + Duration::from_secs_f32(seconds);
            game.speeder_moved(TEST_PLAYER, update, now).unwrap();
            game.player_states[0].pending_update.take().is_some()
        };

        assert!(sent(away, top, 0.0));
        assert!(!sent(away, 1.2 * top, 0.1));
        assert!(sent(pad, 1.2 * top, 0.2));
        assert!(!sent(away, 2.0 * top, 0.3));
        assert!(sent(away, 1.2 * top, 4.0));
        assert!(!sent(away, 1.2 * top, 8.0));
        assert!(sent(away, top, 8.1));
    }

    #[test]
    fn test_no_jump_after_resume() {
        let (mut game, pos) = racing_game_on_the_road();
        let start = Instant::now();
        let update = |at: Vec3| update(at, Vec3::Z, vec![]);
        game.speeder_moved(TEST_PLAYER, update(pos), start).unwrap();
        let first_pos = game.player_states[0].last_pos;

        game.pause_or_resume(TEST_PLAYER, true, start + Duration::from_millis(100))
            .unwrap();
        let resumed = start + Duration::from_secs(600);
        game.pause_or_resume(TEST_PLAYER, false, resumed).unwrap();

        let later = resumed + Duration::from_millis(100);
        game.speeder_moved(TEST_PLAYER, update(pos + Vec3::X * 500.0), later)
            .unwrap();
        assert_eq!(game.player_states[0].last_pos, first_pos);

        game.speeder_moved(TEST_PLAYER, update(pos + Vec3::X * 5.0), later)
            .unwrap();
        assert_ne!(game.player_states[0].last_pos, first_pos);
    }

    #[test]
    fn test_no_jump_after_reset_or_start() {
        let (mut game, pos) = racing_game_on_the_road();
        let end = drive_updates(&mut game, pos, Instant::now(), 6.0, |update| {
            update.is_throttle_pressed = true
        });
        assert!(game.player_states[0].reset_watch.last_reset.is_some());

        let put_at = game.player_states[0].last_pos;
        let after_grace = end + Duration::from_secs(1);
        game.speeder_moved(
            TEST_PLAYER,
            update(pos + Vec3::X * 500.0, Vec3::Z, vec![]),
            after_grace,
        )
        .unwrap();
        assert_eq!(game.player_states[0].last_pos, put_at);

        let mut game = test_race_game();
        let now = Instant::now();
        game.speeder_moved(
            TEST_PLAYER,
            update(Vec3::new(900.0, 0.0, 900.0), Vec3::Z, vec![]),
            now,
        )
        .unwrap();

        game.start_race(now);
        let start_grid =
            start_grid_world_pos(&game.config, game.player_states[0].start_grid_slot_index);
        assert_eq!(game.player_states[0].last_pos, Some(start_grid));

        game.speeder_moved(
            TEST_PLAYER,
            update(Vec3::new(900.0, 0.0, 900.0), Vec3::Z, vec![]),
            now + Duration::from_millis(50),
        )
        .unwrap();
        assert_eq!(game.player_states[0].last_pos, Some(start_grid));
    }

    #[test]
    fn test_gave_up_racer_cannot_finish() {
        let cross = |gave_up: bool| {
            let mut game = test_race_game();
            let start = Instant::now();
            game.phase = SpeederRacePhase::Racing;
            game.race_clock = MinigameStopwatch::new(Some(start));

            let finish_gate =
                (game.config.gates.len().checked_sub(1)).expect("The stage has gates");
            let gate = &game.config.gates[finish_gate];
            let middle = Vec3::new(
                (gate.start.x + gate.end.x) / 2.0,
                0.0,
                (gate.start.y + gate.end.y) / 2.0,
            );
            let along =
                Vec3::new(gate.end.x - gate.start.x, 0.0, gate.end.y - gate.start.y).normalize();
            let across = Vec3::new(-along.z, 0.0, along.x);

            let lap_count = game.config.lap_count;
            let player_state = &mut game.player_states[0];
            player_state.progress.laps = lap_count.checked_sub(1).expect("The stage has laps");
            player_state.progress.next_gate_index = finish_gate;
            if gave_up {
                player_state.progress.status = SpeederRaceFinishStatus::DidNotFinish;
            }
            player_state.last_pos = Some(middle - across * 1.0);

            let update = update(middle + across * 1.0, Vec3::Z, vec![]);
            game.track_progress(0, update, start + Duration::from_secs(100));
            game.player_states[0].progress.finish_time()
        };

        assert!(cross(false).is_some(), "a racer still going finishes");
        assert!(cross(true).is_none());
    }

    #[test]
    fn test_max_players_fit_start_grid() {
        let game = test_race_game();
        let players = game.config.rules.max_players as u32;
        assert!(game.config.check_max_players(players).is_ok());
        assert!(game.config.check_max_players(players + 1).is_err());
    }

    #[test]
    fn test_countdown_started_while_paused_waits() {
        let mut game = test_race_game();
        let start = Instant::now();
        game.pause_or_resume(TEST_PLAYER, true, start).unwrap();
        game.player_states[0].server_state = SpeederRaceServerState::WaitingForFlyOver;
        game.state_changed(
            TEST_PLAYER,
            SpeederRaceClientState::FlyOverFinished as u32,
            start,
        )
        .unwrap();
        assert!(matches!(game.phase, SpeederRacePhase::Countdown { .. }));

        let resume = start + Duration::from_secs(3600);
        game.pause_or_resume(TEST_PLAYER, false, resume).unwrap();
        game.tick(resume, TEST_TICK);
        assert!(matches!(game.phase, SpeederRacePhase::Countdown { .. }));
    }

    #[test]
    fn test_speeders_are_added_after_pick() {
        let mut game = test_race_game();
        let started = game.start(TEST_PLAYER).expect("the game should start");
        assert_eq!(started.len(), 3 + game.npcs.len() + 1);

        let pick = game
            .config
            .speeder_choices
            .iter()
            .find(|choice| {
                choice.actor_file == "Speeder_ZephyrG_bbe.adr" && choice.texture_alias == "Default1"
            })
            .expect("the config should have this speeder")
            .item_guid;

        game.set_owned_speeders(&[game.config.speeder_item_guids()]);
        let broadcasts = game
            .select_speeder(TEST_PLAYER, pick)
            .expect("a listed speeder can be picked");
        let [Broadcast::Single(player, packets)] = broadcasts.as_slice() else {
            panic!("only the picker should be sent speeders");
        };
        assert_eq!(*player, TEST_PLAYER);
        assert_eq!(packets.len(), game.player_states.len());
        assert!(contains(&packets[0], "Speeder_ZephyrG_bbe.adr"));
        assert!(contains(&packets[0], "Speeder_ZephyrG_bbe.cdt"));

        let npc_speeder = |npc_index: usize| &started[3 + npc_index];
        assert!(contains(npc_speeder(FOURTH_NPC), "Speeder_ZephyrG_bbe.adr"));
        assert!(contains(npc_speeder(SECOND_NPC), "Speeder_74Z_bbe.adr"));

        assert!(game.select_speeder(TEST_PLAYER, pick).unwrap().is_empty());

        let mut other = test_race_game();
        assert!(other.select_speeder(TEST_PLAYER, 1).is_err());
    }

    #[test]
    fn test_player_contact_hits_the_npc() {
        let mut game = racing_game_on_straight(1);

        let mass = game.config.speeder.physics.mass;
        let reset_after = Duration::from_millis(game.config.hits.rider_reset_millis.into());
        let npc = &game.npcs[0];
        let (guid, forward) = (npc.guid, npc.forward());
        let npc_right = right_from_yaw(npc.line_yaw_radians);
        let speed_before = npc.forward_speed;
        assert!(
            speed_before > HIT_IMPULSE / mass,
            "the NPC should be driving"
        );

        let player = npc.pos + forward * HIT_GAP + npc_right * HIT_SIDE_OFFSET;
        let now = Instant::now();
        let broadcasts = game.handle_contacts(
            0,
            &update(player, forward, vec![contact(guid, 0.2, false)]),
            now,
        );

        let Some(Broadcast::Multi(receivers, packets)) = broadcasts.first() else {
            panic!("a hit should send the NPC's snapshot at once");
        };
        assert_eq!(receivers, &vec![TEST_PLAYER]);
        assert_eq!(packets.len(), 1);

        let npc = &game.npcs[0];
        let expected = speed_before - HIT_IMPULSE / mass;
        assert!(
            (npc.forward_speed - expected).abs() < HIT_SPEED_TOLERANCE,
            "speed {} should be {expected}",
            npc.forward_speed
        );
        assert!(
            npc.angular_speed().abs() > 0.0,
            "an off-center hit should spin"
        );

        let speed_after = npc.forward_speed;
        let angular_speed_after = npc.angular_speed();
        let apart = player + forward * REPEAT_EXTRA_GAP;
        for record in [contact(guid, 0.2, false), contact(guid, 0.3, true)] {
            let broadcasts = game.handle_contacts(0, &update(apart, forward, vec![record]), now);
            assert!(broadcasts.is_empty());
        }
        assert_eq!(game.npcs[0].forward_speed, speed_after);
        assert_eq!(game.npcs[0].angular_speed(), angular_speed_after);

        game.player_states[0].body = None;
        let mut previous_yaw_radians = game.npcs[0].yaw_radians;
        let mut race_time = game.npc_simulated_time;

        for _ in 0..RECOVERY_TEST_SECONDS * 60 {
            race_time += PHYSICS_STEP;
            game.step_npcs(race_time);
            let yaw_radians = game.npcs[0].yaw_radians;
            assert!(
                normalize_angle(yaw_radians - previous_yaw_radians).abs()
                    < MAX_YAW_CHANGE_RADIANS_PER_STEP
            );
            previous_yaw_radians = yaw_radians;
        }

        assert!(
            game.npcs[0].free_body.is_none(),
            "the NPC should be back on its line"
        );

        assert!(game.reset_riders(now).is_empty());
        let later = now + reset_after;
        let Some(Broadcast::Multi(_, packets)) = game.reset_riders(later).into_iter().next() else {
            panic!("the hit riders should get an animation");
        };
        assert_eq!(packets.len(), 2);
        assert!(game.reset_riders(later).is_empty());
    }

    #[test]
    fn test_sudden_speed_loss_resets_npc_rider() {
        let mut game = test_race_game();
        game.step_npcs(Duration::from_secs(HIT_WARMUP_SECONDS));
        drive_to_straight(&mut game, 1);
        let limit = game.config.hits.rider_reset_speed_change;

        let mut race_time = game.npc_simulated_time + PHYSICS_STEP;
        let lone = game.npcs.len().checked_sub(1).expect("The game has NPCs");
        let driving = game.npcs[lone].forward_speed;
        assert!(!game.step_npcs(race_time).contains(&lone));

        game.npcs[lone].forward_speed = driving - 3.0 * limit;
        race_time += PHYSICS_STEP;
        assert!(game.step_npcs(race_time).contains(&lone));
    }

    #[test]
    fn test_leaver_is_added_on_pick() {
        let mut game = test_race_game_with(&[TEST_PLAYER, TEST_PLAYER + 1]);
        game.player_states[1].has_left = true;
        let item_guid = game.config.speeder_choices[0].item_guid;
        game.set_owned_speeders(&[vec![item_guid]]);

        let broadcasts = game
            .select_speeder(TEST_PLAYER, item_guid)
            .expect("the pick should be accepted");
        let Some(Broadcast::Single(player, packets)) = broadcasts.first() else {
            panic!("the picker should get the speeders");
        };
        assert_eq!(*player, TEST_PLAYER);
        assert_eq!(packets.len(), 2);
        assert_eq!(broadcasts.len(), 1);
    }

    #[test]
    fn test_race_starts_without_slow_fly_over() {
        let mut game = test_race_game_with(&[TEST_PLAYER, TEST_PLAYER + 1, TEST_PLAYER + 2]);
        let now = Instant::now();
        game.loading_stopwatch = MinigameStopwatch::new(Some(now));
        game.state_changed(
            TEST_PLAYER + 1,
            SpeederRaceClientState::FlyOverFinished as u32,
            now,
        )
        .expect("the report is accepted");

        game.player_states[0].server_state = SpeederRaceServerState::WaitingForFlyOver;
        game.state_changed(
            TEST_PLAYER,
            SpeederRaceClientState::FlyOverFinished as u32,
            now,
        )
        .expect("the report is accepted");
        assert!(matches!(game.phase, SpeederRacePhase::Loading));

        let wait = Duration::from_millis(game.config.rules.loading_wait_millis.into());
        game.tick(now + wait - Duration::from_millis(1), TEST_TICK);
        assert!(matches!(game.phase, SpeederRacePhase::Loading));

        game.tick(now + wait, TEST_TICK);
        assert!(matches!(game.phase, SpeederRacePhase::Countdown { .. }));
    }

    #[test]
    fn test_race_starts_when_no_player_reports_a_state() {
        let mut game = test_race_game_with(&[TEST_PLAYER, TEST_PLAYER + 1]);
        let item_guid = game.config.speeder_choices[0].item_guid;
        game.set_owned_speeders(&[vec![item_guid], vec![item_guid]]);
        let now = Instant::now();
        game.loading_stopwatch = MinigameStopwatch::new(Some(now));

        let wait = Duration::from_millis(game.config.rules.loading_wait_millis.into());
        game.tick(now + wait - Duration::from_millis(1), TEST_TICK);
        assert!(matches!(game.phase, SpeederRacePhase::Loading));

        game.tick(now + wait, TEST_TICK);
        assert!(matches!(game.phase, SpeederRacePhase::Countdown { .. }));
    }

    #[test]
    fn test_race_starts_when_a_player_never_picks() {
        let mut game = test_race_game_with(&[TEST_PLAYER, TEST_PLAYER + 1]);
        let item_guid = game.config.speeder_choices[0].item_guid;
        game.set_owned_speeders(&[vec![item_guid], vec![item_guid]]);
        let now = Instant::now();
        game.loading_stopwatch = MinigameStopwatch::new(Some(now));
        game.select_speeder(TEST_PLAYER, item_guid)
            .expect("the pick should be accepted");
        game.state_changed(TEST_PLAYER, SpeederRaceClientState::Loaded as u32, now)
            .expect("the report is accepted");

        let wait = Duration::from_millis(game.config.rules.loading_wait_millis.into());
        game.tick(now + wait - Duration::from_millis(1), TEST_TICK);
        assert!(matches!(game.phase, SpeederRacePhase::Loading));
        assert!(game.player_states[1].speeder_choice_index.is_none());

        let broadcasts = game.tick(now + wait, TEST_TICK);
        assert!(matches!(game.phase, SpeederRacePhase::Countdown { .. }));
        assert_eq!(game.player_states[1].speeder_choice_index, Some(0));
        assert!(
            broadcasts.iter().any(|broadcast| matches!(
                broadcast,
                Broadcast::Single(player, _) if *player == TEST_PLAYER + 1
            )),
            "the player who didn't pick should get their speeder"
        );
    }

    #[test]
    fn test_pick_is_not_made_for_a_player_who_owns_no_speeder() {
        let mut game = test_race_game_with(&[TEST_PLAYER, TEST_PLAYER + 1]);
        let now = Instant::now();
        game.state_changed(TEST_PLAYER, SpeederRaceClientState::Loaded as u32, now)
            .expect("the report is accepted");

        let wait = Duration::from_millis(game.config.rules.loading_wait_millis.into());
        game.tick(now + wait, TEST_TICK);
        assert!(matches!(game.phase, SpeederRacePhase::Countdown { .. }));
        assert!(game.player_states[1].speeder_choice_index.is_none());
    }

    #[test]
    fn test_repeated_clients_ready_is_ignored() {
        let mut game = test_race_game();
        let now = Instant::now();
        let first_report = game
            .state_changed(
                TEST_PLAYER,
                SpeederRaceClientState::ClientsReady as u32,
                now,
            )
            .expect("the first report is accepted");
        assert!(!first_report.is_empty());

        let again = game
            .state_changed(
                TEST_PLAYER,
                SpeederRaceClientState::ClientsReady as u32,
                now,
            )
            .expect("a repeat is not an error");
        assert!(
            again.is_empty(),
            "a repeated ClientsReady must not resend the riders"
        );
    }

    #[test]
    fn test_diverted_npc_follows_the_road_under_it() {
        let mut game = test_race_game();
        let driver = game.config.npc_driver.clone();
        let graph = game.course.graph.clone();
        let npc = &mut game.npcs[0];
        let branch_end = edge_index(&graph, [BRANCH_MIDDLE, FORK_END]);
        let samples = &graph.edges[branch_end].samples;
        let on_branch = samples[samples.len() / 2].pos;
        let distance = npc.route_distance;
        assert!(npc.route.divert_to_road_under(on_branch, distance, &driver));
        assert_eq!(npc.route.graph_edge_at(distance), Some(branch_end));
    }

    #[test]
    fn test_route_lap_index_follows_the_loop_start() {
        let mut game = test_race_game();
        let graph = game.course.graph.clone();
        let npc = &mut game.npcs[0];
        let until = npc.route.end_distance + 2.2 * graph.loop_len;
        npc.route.extend_until(until, &mut npc.rng);

        let route_edges: Vec<SpeederRaceRouteEdge> = npc.route.edges.iter().copied().collect();
        let mut lap_changes = 0;
        for pair in route_edges.windows(2) {
            let (previous, next) = (&pair[0], &pair[1]);
            let previous_edge = &graph.edges[previous.graph_edge_index];
            // Reaching the loop from the start grid does not finish a lap
            let ends_lap = previous_edge.to_point_index == graph.loop_start_point_index
                && graph
                    .loop_distances
                    .is_on_loop(previous_edge.from_point_index);
            assert_eq!(next.lap_index, previous.lap_index + u64::from(ends_lap));

            if ends_lap {
                lap_changes += 1;
                // Moving back across the loop's start returns to the earlier lap
                assert_eq!(
                    npc.route
                        .find_lap_index(Some(next), previous.graph_edge_index),
                    previous.lap_index
                );
            }
        }
        assert!(lap_changes >= 2, "only {lap_changes} laps were planned");
    }

    #[test]
    fn test_wrong_way_delay() {
        let mut game = test_race_game();
        let config = game.config.wrong_way.clone();
        let graph = game.course.graph.clone();
        let sample = graph.edges[0].samples[TRACK_TEST_OFFSET];
        let (pos, yaw_radians) = (sample.pos, sample.yaw_radians);
        let forward = forward_from_yaw(yaw_radians) * WRONG_WAY_SPEED;
        let detector = &mut game.player_states[0].wrong_way;

        let mut time = Duration::ZERO;
        assert!(!detector.update(&config, &game.course.graph, pos, forward * 0.01, time));
        assert!(!detector.update(&config, &game.course.graph, pos, -forward * 0.01, time));

        let delay = Duration::from_millis(config.set_millis.into());
        assert!(!detector.update(&config, &game.course.graph, pos, -forward, time));
        while time + Duration::from_millis(WRONG_WAY_STEP_MILLIS) < delay {
            time += Duration::from_millis(WRONG_WAY_STEP_MILLIS);
            assert!(!detector.update(&config, &game.course.graph, pos, -forward, time));
        }
        assert!(detector.update(&config, &game.course.graph, pos, -forward, delay));
        assert!(detector.is_active);

        assert!(!detector.update(&config, &game.course.graph, pos, forward * 0.01, delay));
        assert!(detector.is_active);
        assert!(detector.update(&config, &game.course.graph, pos, forward, delay));
        assert!(!detector.is_active);
    }

    #[test]
    fn test_rubbing_npcs_are_not_hit() {
        const RUB_OVERLAP: f32 = 0.01;
        let mut game = racing_game_on_straight(2);
        let front = game.npcs[0].clone();
        game.npcs[0].free_body = None;
        let hull_width = game.config.hits.hull_width;
        let side = right_from_yaw(front.yaw_radians) * (hull_width - RUB_OVERLAP);
        let rear = &mut game.npcs[1];
        rear.free_body = None;
        rear.pos = front.pos + side;
        rear.yaw_radians = front.yaw_radians;
        rear.line_yaw_radians = front.line_yaw_radians;
        rear.forward_speed = front.forward_speed;
        rear.lateral_speed = front.lateral_speed;

        assert!(game.resolve_npc_contacts().is_empty());
        assert!(game.npcs.iter().all(|npc| npc.free_body.is_some()));
    }

    #[test]
    fn test_npcs_push_each_other_apart() {
        let mut game = racing_game_on_straight(2);
        let (front_distance, front_offset, front_speed, route) = {
            let front = &game.npcs[0];
            (
                front.route_distance,
                front.line_offset,
                front.forward_speed,
                front.route.clone(),
            )
        };

        game.npcs[0].free_body = None;
        game.npcs[0].lateral_speed = 0.0;

        let rear = &mut game.npcs[1];
        rear.free_body = None;
        rear.lateral_speed = 0.0;
        rear.route = route;
        rear.route_distance = front_distance - (game.config.hits.hull_len - REAR_END_OVERLAP);
        rear.line_offset = front_offset;
        rear.forward_speed = front_speed + REAR_END_CLOSING_SPEED;
        let rear_speed = rear.forward_speed;

        let touched_npc_indices = game.step_npcs(game.npc_simulated_time + PHYSICS_STEP);
        assert!(touched_npc_indices.contains(&0) && touched_npc_indices.contains(&1));
        assert!(game.npcs[1].forward_speed < rear_speed - MIN_SPEED_EXCHANGE);
        assert!(game.npcs[0].forward_speed > front_speed + MIN_SPEED_EXCHANGE);

        game.npcs[0].pos = game.npcs[1].pos + Vec3::X * FAR_AWAY;
        let (first_speed, second_speed) = (game.npcs[0].forward_speed, game.npcs[1].forward_speed);
        assert!(game.resolve_npc_contacts().is_empty());
        assert_eq!(
            (game.npcs[0].forward_speed, game.npcs[1].forward_speed),
            (first_speed, second_speed)
        );
    }

    #[test]
    fn test_places_follow_race_progress() {
        let mut game = warmed_up_racing_game();
        let count = game.npcs.len();
        let player_count = game.player_states.len();

        for (npc_index, npc) in game.npcs.iter_mut().enumerate() {
            npc.progress.laps = npc_index as u32;
        }

        let places = game.places();
        for npc_index in 1..count {
            assert!(places[player_count + npc_index] < places[player_count + npc_index - 1]);
        }

        let lap = game.course.lap_metrics.clone();
        let room = |game: &SpeederRaceGame| {
            let progress = &game.npcs[0].progress;
            let segment_index = lap.segment_index(progress);
            let along = game.race_progresses()[player_count] - lap.race_progress(progress, None);
            along > 2.0 * PLACE_TEST_GAP
                && segment_progress_len(&lap, segment_index) - along > 3.0 * PLACE_TEST_GAP
        };

        for _ in 0..PLACE_TEST_SEARCH_SECONDS {
            if room(&game) {
                break;
            }
            game.step_npcs(game.npc_simulated_time + Duration::from_secs(1));
        }
        assert!(room(&game), "an NPC should be between two gates");

        game.npcs[1] = game.npcs[0].clone();
        game.npcs[0].route_distance += PLACE_TEST_GAP;
        assert!(game.places()[player_count] < game.places()[player_count + 1]);

        game.npcs[1].route_distance += 2.0 * PLACE_TEST_GAP;
        assert!(game.places()[player_count] > game.places()[player_count + 1]);
    }

    // A long gap between accepted updates must not skip a gate, wherever the player drives
    #[test]
    fn test_chords_along_the_road_cross_gates() {
        let game = test_race_game();
        for (gate_index, gate) in game.config.gates.iter().enumerate() {
            let center = gate_center(gate);
            let (edge, near) = game
                .course
                .graph
                .edges
                .iter()
                .flat_map(|edge| (0..edge.samples.len()).map(move |index| (edge, index)))
                .min_by(|(first, first_index), (second, second_index)| {
                    let distance = |edge: &SpeederRaceGraphEdge, index: usize| {
                        edge.samples[index].pos.xz().distance(center)
                    };
                    distance(first, *first_index).total_cmp(&distance(second, *second_index))
                })
                .unwrap();

            for lateral_fraction in [-1.0, -0.75, -0.5, 0.0, 0.5, 0.75, 1.0] {
                let lane: Vec<Vec2> = edge
                    .samples
                    .iter()
                    .map(|sample| {
                        sample.pos.xz()
                            + horizontal_right_from_yaw(sample.yaw_radians)
                                * sample.half_width
                                * lateral_fraction
                    })
                    .collect();
                for before in lane[..near].iter() {
                    for after in lane[near + 1..].iter() {
                        let line_start = gate.start + (gate.start - gate.end) * 50.0;
                        let line_end = gate.end + (gate.end - gate.start) * 50.0;
                        let is_across = segments_cross(*before, *after, line_start, line_end);
                        assert!(
                            !is_across || segments_cross(*before, *after, gate.start, gate.end),
                            "gate {gate_index}: {} m chord at {lateral_fraction} of the half width",
                            before.distance(*after)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn test_race_progress_follows_gates() {
        let game = test_race_game();
        let lap = game.course.lap_metrics.as_ref();
        let gates = &game.config.gates;
        for (gate_index, gate) in gates.iter().enumerate() {
            let previous = gates[(gate_index + gates.len() - 1) % gates.len()].clone();
            let progress = SpeederRaceProgress {
                next_gate_index: gate_index,
                ..Default::default()
            };
            let at = |gate: &SpeederRaceGate| {
                let center = gate_center(gate);
                let height = game
                    .course
                    .graph
                    .nearest_road_height(Vec3::new(center.x, 0.0, center.y))?;
                Some(Vec3::new(center.x, height, center.y))
            };

            let start = game.race_progress(&progress, at(&previous));
            let end = game.race_progress(&progress, at(gate));
            let expected = segment_progress_len(lap, gate_index);
            assert!(expected > 0.0);
            assert!(
                (end - start - expected).abs() < LOOP_POSITION_TOLERANCE,
                "gate {gate_index}: {start} to {end}, expected {expected}"
            );
        }
    }

    #[test]
    fn test_npcs_start_facing_start_rotation() {
        let game = test_race_game();
        let rotation = game.config.start_rot;
        let expected = rotation.x.atan2(rotation.z);
        for npc in &game.npcs {
            assert!(normalize_angle(npc.yaw_radians - expected).abs() < 1e-4);
        }
    }

    #[test]
    fn test_player_pushes_npc_aside() {
        let mut game = warmed_up_racing_game();
        game.npcs.truncate(1);

        game.npcs[0].free_body = None;
        game.npcs[0].yaw_radians = game.npcs[0].line_yaw_radians;

        let hits = game.config.hits.clone();
        let npc = &game.npcs[0];
        let (forward, side) = (npc.forward(), right_from_yaw(npc.yaw_radians));
        let origin = npc.pos - side * PRESS_DEPTH - forward * hits.hull_center_offset;
        let speed = side.xz() * PRESS_SPEED;
        game.player_states[0].body = Some(SpeederRacePlayerBody {
            hull: SpeederRaceHull::new(&hits, origin.xz(), forward.xz()),
            speed,
            angular_speed: 0.0,
        });

        let push = side.xz();
        let before = game.npcs[0].horizontal_speed().dot(push);
        assert_eq!(game.resolve_npc_contacts(), vec![0]);
        assert!(game.npcs[0].horizontal_speed().dot(push) > before + MIN_SPEED_EXCHANGE);
    }

    #[test]
    fn test_overlapping_update_pushes_npc_and_sends_snapshot() {
        let mut game = test_race_game();
        game.phase = SpeederRacePhase::Racing;
        drive_to_straight(&mut game, 1);
        let npc = &game.npcs[0];
        let (forward, side) = (npc.forward(), right_from_yaw(npc.yaw_radians));
        let before = npc.horizontal_speed().dot(side.xz());

        let player = npc.pos - side * PRESS_DEPTH;
        let mut update = update(player, forward, Vec::new());
        update.speed = Pos3::from(side * PRESS_SPEED);
        let broadcasts = game.handle_contacts(0, &update, Instant::now());

        assert_eq!(
            broadcasts.len(),
            1,
            "the pushed NPC's snapshot should go out"
        );
        let after = game.npcs[0].horizontal_speed().dot(side.xz());
        assert!(after > before + MIN_SPEED_EXCHANGE);
    }

    #[test]
    fn test_npcs_race_on_for_podium_player() {
        let mut game = test_race_game();
        game.phase = SpeederRacePhase::Racing;
        game.player_states[0].server_state = SpeederRaceServerState::RaceFinished;
        assert!(game.player_states[0].is_viewing_podium());

        let broadcasts = game.npc_snapshots();
        let Some(Broadcast::Multi(receivers, packets)) = broadcasts.first() else {
            panic!("the NPCs' snapshots should still be sent");
        };
        assert_eq!(receivers, &vec![TEST_PLAYER]);
        assert_eq!(packets.len(), game.npcs.len());
    }

    #[test]
    fn test_lone_podium_shows_projected_finishes() {
        let mut game = test_race_game();
        game.phase = SpeederRacePhase::Racing;
        let race_time = Duration::from_secs(HIT_WARMUP_SECONDS);
        game.step_npcs(race_time);
        game.player_states[0].progress.status = SpeederRaceFinishStatus::Finished(race_time);
        game.player_states[0].server_state = SpeederRaceServerState::RaceFinished;

        let finishes = game.projected_finish_seconds(race_time);
        let npc_start = game.player_states.len();
        assert_eq!(finishes[0], race_time.as_secs_f32());
        assert!(
            finishes[npc_start..]
                .iter()
                .all(|seconds| *seconds > race_time.as_secs_f32()),
            "unfinished NPCs should be projected to finish later"
        );
    }

    #[test]
    fn test_npc_stops_after_finish() {
        let mut game = warmed_up_racing_game();
        game.npcs.truncate(1);
        assert!(
            game.npcs[0].forward_speed > 0.0,
            "the NPC should be driving"
        );

        let race_time = game.npc_simulated_time;
        game.npcs[0].progress.status = SpeederRaceFinishStatus::Finished(race_time);
        game.step_npcs(race_time + Duration::from_secs(FINISH_STOP_SECONDS));
        assert!(game.npcs[0].forward_speed < STOPPED_SPEED);
        assert!(!game.npcs[0].is_throttle_pressed);
    }

    #[test]
    fn test_side_grip_friction_limit() {
        let game = test_race_game();
        let npc = &game.npcs[0];
        let physics = &game.config.speeder.physics;

        let small = npc.apply_side_grip(&game.config, SMALL_SLIP);
        assert!(small < SMALL_SLIP);
        assert!(small > SMALL_SLIP * (1.0 - WHEEL_SIDE_CORRECTION));
        assert!((npc.apply_side_grip(&game.config, -SMALL_SLIP) + small).abs() < f32::EPSILON);

        let held = physics.center_side_friction_sliding * physics.gravity * PHYSICS_STEP_SECONDS;
        let large = npc.apply_side_grip(&game.config, LARGE_SLIP);
        assert!((LARGE_SLIP - large - held).abs() < HELD_TOLERANCE);
    }

    #[test]
    fn test_hit_turns_npc_by_players_turn() {
        let mut game = test_race_game();
        game.phase = SpeederRacePhase::Racing;
        drive_to_straight(&mut game, 1);
        let npc = &game.npcs[0];
        let (guid, forward) = (npc.guid, npc.forward());
        let npc_right = right_from_yaw(npc.yaw_radians);
        let angular_speed_before = npc.angular_speed();

        let angular_speed_change = |behind: Vec3, player_angular_speed: f32| {
            let mut game = game.clone();
            let mut update = update(behind, forward, Vec::new());
            game.handle_contacts(0, &update, Instant::now());
            update.collisions = vec![contact(guid, 0.2, false)];
            update.angular_speed = Pos3::from(Vec3::Y * player_angular_speed);
            game.handle_contacts(0, &update, Instant::now());
            game.npcs[0].angular_speed() - angular_speed_before
        };

        let straight = game.npcs[0].pos - forward * HIT_GAP;
        assert!(angular_speed_change(straight, 0.0).abs() < ANGULAR_SPEED_TOLERANCE);

        let off_center = straight + npc_right * HIT_SIDE_OFFSET;
        let change_without_turn = angular_speed_change(off_center, 0.0);
        let change_with_turn = angular_speed_change(off_center, PLAYER_ANGULAR_SPEED);
        let expected = -PLAYER_ANGULAR_SPEED / YAW_STEP_FACTOR;
        assert!(
            (change_with_turn - change_without_turn - expected).abs() < ANGULAR_SPEED_TOLERANCE,
            "{change_with_turn} {change_without_turn}"
        );
    }

    #[test]
    fn test_side_by_side_hulls_touch_at_middle() {
        let hits = test_race_game().config.hits.clone();
        let forward = Vec2::Y;
        let hull1 = SpeederRaceHull::new(&hits, Vec2::ZERO, forward);
        let forward_offset = hits.hull_len / 4.0;
        let hull2 = SpeederRaceHull::new(
            &hits,
            Vec2::new(
                hits.hull_width - SIDE_OVERLAP,
                forward_offset - hits.hull_center_offset * 0.0,
            ),
            forward,
        );

        let contact = hull_contact(&hull1, &hull2);
        assert!(contact.penetration > 0.0);
        let middle = (hull1.center.y + hull2.center.y) / 2.0;
        assert!(
            (contact.point.y - middle).abs() < POINT_TOLERANCE,
            "{:?} {middle}",
            contact.point
        );
    }

    #[test]
    fn test_leaver_keeps_bike_for_waiting_player() {
        let ready = SpeederRaceClientState::ClientsReady as u32;
        let passed = SpeederRaceClientState::NpcsReady as u32;
        let mut game = test_race_game_with(&[TEST_PLAYER, TEST_PLAYER + 1, TEST_PLAYER + 2]);
        let guids = game.config.speeder_item_guids();
        game.set_owned_speeders(&[guids.clone(), guids.clone(), guids.clone()]);

        game.select_speeder(TEST_PLAYER + 1, guids[0]).unwrap();
        game.select_speeder(TEST_PLAYER + 2, guids[0]).unwrap();
        game.player_states[0].has_left = true;
        game.player_states[2].state = Some(SpeederRaceClientState::NpcsReady);

        let broadcasts = game.remove_speeder_broadcasts(0);
        let singles: Vec<u32> = broadcasts
            .iter()
            .filter_map(|broadcast| match broadcast {
                Broadcast::Single(player, _) => Some(*player),
                _ => None,
            })
            .collect();
        assert_eq!(singles, vec![TEST_PLAYER + 1]);
        assert!(broadcasts
            .iter()
            .any(|broadcast| matches!(broadcast, Broadcast::Multi(players, _) if players == &vec![TEST_PLAYER + 2])));
        assert_eq!(game.player_states[1].pending_leaver_guids.len(), 1);
        assert!(game.player_states[2].pending_leaver_guids.is_empty());

        game.state_changed(TEST_PLAYER + 1, ready, Instant::now())
            .unwrap();
        assert_eq!(game.player_states[1].pending_leaver_guids.len(), 1);
        let after = game
            .state_changed(TEST_PLAYER + 1, passed, Instant::now())
            .unwrap();
        assert!(game.player_states[1].pending_leaver_guids.is_empty());
        assert!(after
            .iter()
            .any(|broadcast| matches!(broadcast, Broadcast::Single(player, packets) if *player == TEST_PLAYER + 1 && packets.len() == 1)));
    }

    #[test]
    fn test_late_picker_gets_leavers_bike() {
        let mut game = test_race_game_with(&[TEST_PLAYER, TEST_PLAYER + 1]);
        let guids = game.config.speeder_item_guids();
        game.set_owned_speeders(&[guids.clone(), guids.clone()]);
        game.player_states[0].has_left = true;

        let broadcasts = game.remove_speeder_broadcasts(0);
        assert!(broadcasts.is_empty());
        assert_eq!(game.player_states[1].pending_leaver_guids.len(), 1);

        let sent = game.select_speeder(TEST_PLAYER + 1, guids[0]).unwrap();
        let Some(Broadcast::Single(_, packets)) = sent.first() else {
            panic!("the picker should be sent speeders");
        };
        assert_eq!(packets.len(), 2);
    }

    #[test]
    fn test_leaver_is_removed_for_others() {
        let mut game = test_race_game_with(&[
            TEST_PLAYER,
            TEST_PLAYER + 1,
            TEST_PLAYER + 2,
            TEST_PLAYER + 3,
        ]);
        game.player_states[1].has_left = true;
        game.player_states[2].server_state = SpeederRaceServerState::RaceFinished;

        game.player_states[3].state = Some(SpeederRaceClientState::NpcsReady);
        let broadcasts = game.remove_speeder_broadcasts(0);
        let [Broadcast::Multi(receivers, packets)] = broadcasts.as_slice() else {
            panic!("the racer still in the race should be told");
        };
        assert_eq!(receivers, &vec![TEST_PLAYER + 3]);
        assert_eq!(packets.len(), 1);

        game.player_states[3].has_left = true;
        assert!(game.remove_speeder_broadcasts(0).is_empty());
    }

    fn game_with_departed_podium_finisher() -> SpeederRaceGame {
        let mut game = test_race_game_with(&[
            TEST_PLAYER,
            TEST_PLAYER + 1,
            TEST_PLAYER + 2,
            TEST_PLAYER + 3,
        ]);
        game.player_states[0].progress.status =
            SpeederRaceFinishStatus::Finished(Duration::from_secs(10));
        game.player_states[0].has_left = true;
        game.player_states[1].server_state = SpeederRaceServerState::RaceFinished;
        game
    }

    #[test]
    fn test_podium_viewers_keep_departed_podium_finisher() {
        let game = game_with_departed_podium_finisher();

        assert_eq!(
            game.removal_recipients_to_skip(TEST_PLAYER),
            vec![TEST_PLAYER + 1]
        );
    }

    #[test]
    fn test_departed_podium_finisher_is_re_added_when_racer_reaches_podium() {
        let mut game = game_with_departed_podium_finisher();
        game.player_states[2].progress.status =
            SpeederRaceFinishStatus::Finished(Duration::from_secs(20));
        game.restore_removed_player(TEST_PLAYER, |_| vec![vec![1, 2, 3]]);

        let broadcasts = game.show_podiums(Instant::now(), Duration::from_secs(30));
        let [Broadcast::Single(player, packets)] = broadcasts.as_slice() else {
            panic!("only the finished racer should be sent to the podium");
        };
        assert_eq!(*player, TEST_PLAYER + 2);
        assert_eq!(packets.len(), 3);
        assert_eq!(packets[0], vec![1, 2, 3]);
        assert_eq!(
            packets[2],
            game.state_packet(SpeederRaceServerState::RaceFinished)
        );
    }

    #[test]
    fn test_every_departed_podium_finisher_is_re_added_before_the_podium() {
        let mut game = game_with_departed_podium_finisher();
        game.player_states[2].progress.status =
            SpeederRaceFinishStatus::Finished(Duration::from_secs(12));
        game.player_states[2].has_left = true;
        game.player_states[3].progress.status =
            SpeederRaceFinishStatus::Finished(Duration::from_secs(20));
        game.restore_removed_player(TEST_PLAYER, |_| vec![vec![1]]);
        game.restore_removed_player(TEST_PLAYER + 2, |_| vec![vec![2]]);

        let broadcasts = game.show_podiums(Instant::now(), Duration::from_secs(30));
        let [Broadcast::Single(player, packets)] = broadcasts.as_slice() else {
            panic!("only the finished racer should be sent to the podium");
        };
        assert_eq!(*player, TEST_PLAYER + 3);
        assert_eq!(packets.len(), 4);
        assert_eq!(&packets[..2], &[vec![1], vec![2]]);
    }

    #[test]
    fn test_departed_racer_who_did_not_finish_is_not_re_added() {
        let mut game = game_with_departed_podium_finisher();
        game.player_states[0].progress.status = SpeederRaceFinishStatus::DidNotFinish;

        game.restore_removed_player(TEST_PLAYER, |_| vec![vec![1, 2, 3]]);
        assert!(game.removal_recipients_to_skip(TEST_PLAYER).is_empty());
        assert!(game.player_states[0].departed_rider_add_packets.is_empty());
    }

    #[test]
    fn test_departed_finisher_outside_podium_places_is_not_re_added() {
        let mut game = game_with_departed_podium_finisher();
        assert!(
            game.npcs.len()
                >= game
                    .config
                    .definition
                    .packet_config
                    .podium_placement_offsets
                    .len()
        );
        for npc in &mut game.npcs {
            npc.progress.status = SpeederRaceFinishStatus::Finished(Duration::from_secs(1));
        }

        game.restore_removed_player(TEST_PLAYER, |_| vec![vec![1, 2, 3]]);
        assert!(game.removal_recipients_to_skip(TEST_PLAYER).is_empty());
        assert!(game.player_states[0].departed_rider_add_packets.is_empty());
    }

    #[test]
    fn test_departed_podium_finisher_is_kept_for_later_without_podium_viewers() {
        let mut game = game_with_departed_podium_finisher();
        game.player_states[1].server_state = SpeederRaceServerState::Racing;

        game.restore_removed_player(TEST_PLAYER, |_| vec![vec![1, 2, 3]]);
        assert!(game.removal_recipients_to_skip(TEST_PLAYER).is_empty());
        assert_eq!(
            game.player_states[0].departed_rider_add_packets,
            vec![vec![1, 2, 3]]
        );
    }

    #[test]
    fn test_far_contact_only_resets_riders() {
        let mut game = warmed_up_racing_game();
        game.npcs.truncate(1);
        let npc = &game.npcs[0];
        let (guid, forward, speed) = (npc.guid, npc.forward(), npc.forward_speed);

        let far = npc.pos + forward * HIT_GAP * FAR_FACTOR;
        let broadcasts = game.handle_contacts(
            0,
            &update(far, forward, vec![contact(guid, 0.2, false)]),
            Instant::now(),
        );
        assert!(broadcasts.is_empty());
        assert_eq!(game.npcs[0].forward_speed, speed);
        assert!(game.npcs[0].rider_reset.is_some());
    }

    #[test]
    fn test_npcs_finish_the_race() {
        let mut game = test_race_game();
        let max_race_time = game.config.max_race_time();

        let mut race_time = Duration::ZERO;
        while race_time < max_race_time {
            race_time += SIMULATION_STEP;
            game.step_npcs(race_time);
        }

        let finishes: Vec<Option<Duration>> = game
            .npcs
            .iter()
            .map(|npc| npc.progress.finish_time())
            .collect();
        for (npc, finish) in game.npcs.iter().zip(&finishes) {
            println!(
                "{}: pace {:.3}, laps {}, finish {:?}",
                npc.name, npc.pace, npc.progress.laps, finish
            );
        }

        assert!(
            finishes.iter().all(|finish| finish.is_some()),
            "every NPC should finish within the race time limit"
        );
    }

    #[test]
    fn test_npc_follows_speed_of_npc_ahead() {
        let mut game = test_race_game();
        game.npcs[0].free_body = None;
        let driver = &game.config.npc_driver;
        let npc = &game.npcs[0];

        let leader = leader_of(npc, driver.follow_gap, 0.0, LEADER_SPEED);
        let cap = npc.follow_speed_cap(driver, OWN_PROGRESS, MID_RACE_REMAINING, &[leader]);
        assert_eq!(cap, Some(LEADER_SPEED));

        let nearer = leader_of(npc, driver.follow_gap / 2.0, 0.0, LEADER_SPEED - 5.0);
        let cap = npc.follow_speed_cap(driver, OWN_PROGRESS, MID_RACE_REMAINING, &[leader, nearer]);
        assert_eq!(cap, Some(LEADER_SPEED - 5.0));
    }

    #[test]
    fn test_npc_does_not_follow_slow_npc() {
        let mut game = test_race_game();
        game.npcs[0].free_body = None;
        let driver = &game.config.npc_driver;
        let npc = &game.npcs[0];

        let leader = leader_of(npc, driver.follow_gap, 0.0, driver.follow_min_speed / 2.0);
        let cap = npc.follow_speed_cap(driver, OWN_PROGRESS, MID_RACE_REMAINING, &[leader]);
        assert_eq!(cap, None);
    }

    #[test]
    fn test_npc_closes_up_on_far_leader() {
        const EXTRA_GAP: f32 = 20.0;
        let mut game = test_race_game();
        game.npcs[0].free_body = None;
        let driver = &game.config.npc_driver;
        let npc = &game.npcs[0];

        let leader = leader_of(npc, driver.follow_gap + EXTRA_GAP, 0.0, LEADER_SPEED);
        let cap = npc.follow_speed_cap(driver, OWN_PROGRESS, MID_RACE_REMAINING, &[leader]);
        let expected_cap = LEADER_SPEED + driver.follow_gap_gain * EXTRA_GAP;
        assert!(
            cap.is_some_and(|cap| (cap - expected_cap).abs() < 1e-3),
            "{cap:?}"
        );
    }

    #[test]
    fn test_npc_leader_must_be_close_ahead() {
        let mut game = test_race_game();
        game.npcs[0].free_body = None;
        let driver = &game.config.npc_driver;
        let npc = &game.npcs[0];
        let cap =
            |leader| npc.follow_speed_cap(driver, OWN_PROGRESS, MID_RACE_REMAINING, &[leader]);

        assert_eq!(
            cap(leader_of(
                npc,
                -driver.follow_distance / 2.0,
                0.0,
                LEADER_SPEED
            )),
            None
        );

        assert_eq!(
            cap(leader_of(
                npc,
                driver.follow_distance * 2.0,
                0.0,
                LEADER_SPEED
            )),
            None
        );

        let aside = driver.follow_lateral_range * 2.0;
        assert_eq!(
            cap(leader_of(
                npc,
                driver.follow_distance / 2.0,
                aside,
                LEADER_SPEED
            )),
            None
        );

        // Close by on the road, but a lap away in the race
        let mut lapped = leader_of(npc, driver.follow_distance / 2.0, 0.0, LEADER_SPEED);
        lapped.race_progress += driver.follow_distance * 10.0;
        assert_eq!(cap(lapped), None);

        let mut finished = leader_of(npc, driver.follow_distance / 2.0, 0.0, LEADER_SPEED);
        finished.finished = true;
        assert_eq!(cap(finished), None);

        let mut slightly_slower = leader_of(npc, driver.follow_distance / 2.0, 0.0, LEADER_SPEED);
        slightly_slower.npc_pace = Some(npc.pace - driver.follow_pace_tolerance / 2.0);
        assert!(cap(slightly_slower).is_some());

        let mut slower = slightly_slower;
        slower.npc_pace = Some(npc.pace - driver.follow_pace_tolerance * 2.0);
        assert_eq!(cap(slower), None);
    }

    #[test]
    fn test_npc_stops_following_near_finish_or_after_hit() {
        let mut game = test_race_game();
        game.npcs[0].free_body = None;
        let driver = game.config.npc_driver.clone();
        let leader = leader_of(
            &game.npcs[0],
            driver.follow_distance / 2.0,
            0.0,
            LEADER_SPEED,
        );

        let near_finish = driver.follow_release_distance;
        assert_eq!(
            game.npcs[0].follow_speed_cap(&driver, OWN_PROGRESS, near_finish, &[leader]),
            None
        );

        let just_outside = near_finish + 1.0;
        assert!(game.npcs[0]
            .follow_speed_cap(&driver, OWN_PROGRESS, just_outside, &[leader])
            .is_some());

        game.npcs[0].free_body = Some(SpeederRaceFreeBody {
            pos: game.npcs[0].horizontal_pos(),
            speed: Vec2::ZERO,
            yaw_radians: 0.0,
            angular_speed: 0.0,
            steering: 0.0,
        });
        assert_eq!(
            game.npcs[0].follow_speed_cap(&driver, OWN_PROGRESS, MID_RACE_REMAINING, &[leader]),
            None
        );
    }

    #[test]
    fn test_follower_stays_under_cap() {
        let mut game = test_race_game();
        let driver = game.config.npc_driver.clone();
        let top_speed = game.npc_top_speed();
        let npc = &mut game.npcs[0];
        npc.follow_speed_cap = Some(LEADER_SPEED);

        for _ in 0..600 {
            npc.accelerate(&driver, top_speed);
            assert!(npc.forward_speed <= LEADER_SPEED + f32::EPSILON * LEADER_SPEED);
        }

        npc.follow_speed_cap = None;
        for _ in 0..600 {
            npc.accelerate(&driver, top_speed);
        }
        assert!(npc.forward_speed > LEADER_SPEED);
    }

    #[test]
    fn test_fork_group_takes_same_branches() {
        const SEEDS: u64 = 20;

        let graph = test_race_game().course.graph;
        let fork_edge_indices = [
            edge_index(&graph, [FORK_START, FORK_END]),
            edge_index(&graph, [FORK_START, BRANCH_MIDDLE]),
        ];

        let fork_choices = |edges: &[usize]| -> Vec<usize> {
            edges
                .iter()
                .copied()
                .filter(|edge| fork_edge_indices.contains(edge))
                .collect()
        };

        let mut differing_count = 0;
        for seed in 0..SEEDS {
            let routes = grouped_npc_edges(seed, BRANCH_FORK_WEIGHT);
            let npc_choices: Vec<Vec<usize>> = routes
                .iter()
                .map(|(_, edges)| fork_choices(edges))
                .collect();
            assert_eq!(npc_choices.len(), 4);

            assert_eq!(
                npc_choices[0], npc_choices[1],
                "the first fork group, seed {seed}"
            );
            assert_eq!(
                npc_choices[2], npc_choices[3],
                "the second fork group, seed {seed}"
            );

            differing_count += (npc_choices[0] != npc_choices[2]) as u32;
        }

        assert!(differing_count > 0);
    }

    #[test]
    fn test_fork_is_chosen_by_lap() {
        let mut game = test_race_game();
        let graph = game.course.graph.clone();
        let (branch, main) = (
            edge_index(&graph, [FORK_START, BRANCH_MIDDLE]),
            edge_index(&graph, [FORK_START, FORK_END]),
        );

        let npc = &mut game.npcs[1];
        let until = npc.route.end_distance + 2.2 * npc.route.graph.loop_len;
        npc.route.extend_until(until, &mut npc.rng);
        let lap_indices_of = |edge: usize| -> Vec<u64> {
            npc.route
                .edges
                .iter()
                .filter(|route_edge| route_edge.graph_edge_index == edge)
                .map(|route_edge| route_edge.lap_index)
                .filter(|&lap_index| lap_index < 2)
                .collect()
        };

        assert_eq!(lap_indices_of(branch), [0]);
        assert_eq!(lap_indices_of(main), [1]);
    }

    #[test]
    fn test_fork_with_zero_weight_is_never_taken() {
        let graph = test_race_game().course.graph;
        let branch = edge_index(&graph, [FORK_START, BRANCH_MIDDLE]);

        for seed in 0..10 {
            let mut game =
                test_race_game_tweaked(&[TEST_PLAYER], SmallRng::seed_from_u64(seed), |config| {
                    set_branch_fork_weight(config, 0)
                });

            let npc = &mut game.npcs[3];
            let until = npc.route.end_distance + 2.2 * npc.route.graph.loop_len;
            npc.route.extend_until(until, &mut npc.rng);
            assert!(
                npc.route
                    .edges
                    .iter()
                    .all(|route_edge| route_edge.graph_edge_index != branch),
                "seed {seed}"
            );
        }
    }

    #[test]
    fn test_npc_makes_up_detour_time() {
        let mut game =
            test_race_game_tweaked(&[TEST_PLAYER], SmallRng::seed_from_u64(0), |config| {
                config.npc_driver.detour_make_up_speed = 0.05;
            });

        let npc = &mut game.npcs[3];
        let edge = npc
            .route
            .graph_edge_at(npc.route_distance)
            .expect("the NPC starts on an edge");

        npc.route.detour_seconds_by_edge_index.insert(edge, 2.0);
        npc.update_make_up(&game.config.npc_driver);
        assert_eq!(npc.make_up_speed_factor, 1.05);
        assert!(npc.owed_detour_seconds > 1.9);

        let mut step_count = 0;
        while npc.owed_detour_seconds > 0.0 {
            npc.update_make_up(&game.config.npc_driver);
            step_count += 1;
            assert!(step_count < 100_000);
        }

        npc.update_make_up(&game.config.npc_driver);
        assert_eq!(npc.make_up_speed_factor, 1.0);
        let seconds = step_count as f32 * PHYSICS_STEP_SECONDS;
        assert!((40.0..44.0).contains(&seconds), "{seconds}");
    }

    #[test]
    fn test_npc_takes_leaders_branch() {
        let graph = test_race_game().course.graph;
        let (branch, main) = (
            edge_index(&graph, [FORK_START, BRANCH_MIDDLE]),
            edge_index(&graph, [FORK_START, FORK_END]),
        );

        for (leader_edge_indices, desired, undesired) in
            [(vec![branch], branch, main), (vec![main], main, branch)]
        {
            for seed in 0..5 {
                let mut game = test_race_game_tweaked(
                    &[TEST_PLAYER],
                    SmallRng::seed_from_u64(seed),
                    |config| set_branch_fork_weight(config, MAIN_FORK_WEIGHT),
                );

                let npc = &mut game.npcs[3];
                npc.route.leader_edge_indices = leader_edge_indices.clone();
                let until = npc.route.end_distance + 2.2 * npc.route.graph.loop_len;
                npc.route.extend_until(until, &mut npc.rng);
                let edges: Vec<usize> = npc
                    .route
                    .edges
                    .iter()
                    .map(|route_edge| route_edge.graph_edge_index)
                    .collect();

                assert!(edges.contains(&desired), "seed {seed}: {edges:?}");
                assert!(!edges.contains(&undesired), "seed {seed}: {edges:?}");
            }
        }
    }

    #[test]
    fn test_followers_are_given_their_leaders_route() {
        let mut game = test_race_game();
        let leader_edge_indices: Vec<usize> = game.npcs[0]
            .route
            .edges
            .iter()
            .map(|route_edge| route_edge.graph_edge_index)
            .collect();

        let leader_pos = game.npcs[0].pos;
        let (distance, yaw_radians) = (game.npcs[0].route_distance, game.npcs[0].yaw_radians);
        let follower = &mut game.npcs[1];
        follower.pos = leader_pos - forward_from_yaw(yaw_radians) * 10.0;
        follower.route_distance = distance - 10.0;
        follower.yaw_radians = yaw_radians;

        game.npcs[0].forward_speed = game.config.npc_driver.follow_min_speed;
        game.npcs[1].pace = game.npcs[0].pace;
        game.update_follow_speed_caps();
        assert_eq!(game.npcs[1].route.leader_edge_indices, leader_edge_indices);
    }

    #[test]
    fn test_npcs_beside_each_other_steer_apart() {
        const OVERLAP_FRACTION: f32 = 0.5;
        const FAR_AHEAD: f32 = 40.0;
        const SETTLE_SECONDS: usize = 30;

        let mut game = test_race_game();
        game.phase = SpeederRacePhase::Racing;

        for _ in 0..SETTLE_SECONDS {
            if game.npcs.iter().take(3).all(|npc| npc.free_body.is_none()) {
                break;
            }
            game.step_npcs(game.npc_simulated_time + Duration::from_secs(1));
        }

        game.npcs.truncate(3);
        assert!(game.npcs.iter().all(|npc| npc.free_body.is_none()));

        let width = game.config.hits.hull_width;
        let right = right_from_yaw(game.npcs[0].yaw_radians);
        let forward = Vec3::new(-right.z, 0.0, right.x);
        let first_npc = game.npcs[0].clone();

        game.npcs[1].pos = first_npc.pos + right * width * OVERLAP_FRACTION;
        game.npcs[1].yaw_radians = first_npc.yaw_radians;
        game.npcs[2].pos = first_npc.pos + forward * FAR_AHEAD;
        game.npcs[2].yaw_radians = first_npc.yaw_radians;

        game.update_avoidance();
        let (left_one, right_one, far_one) = (&game.npcs[0], &game.npcs[1], &game.npcs[2]);
        assert!(left_one
            .avoidance_offset
            .is_some_and(|offset| offset < left_one.line_offset));
        assert!(right_one
            .avoidance_offset
            .is_some_and(|offset| offset > right_one.line_offset));
        assert!(far_one.avoidance_offset.is_none());
    }

    #[test]
    fn test_slide_distance_follows_slip() {
        let game = test_race_game();
        let npc = &game.npcs[0];
        let config = &game.config;

        assert_eq!(npc.slide_distance(config, 0.0), 0.0);

        let right_distance = npc.slide_distance(config, 2.0);
        assert!(right_distance > 0.0);
        assert_eq!(npc.slide_distance(config, -2.0), -right_distance);
        assert!(npc.slide_distance(config, 4.0) > right_distance);
    }

    #[test]
    fn test_npc_steers_away_from_player() {
        const OVERLAP_FRACTION: f32 = 0.5;
        let mut game = test_race_game();
        game.phase = SpeederRacePhase::Racing;
        game.npcs.truncate(1);
        game.npcs[0].free_body = None;

        let npc = game.npcs[0].clone();
        let width = game.config.hits.hull_width;
        let right = horizontal_right_from_yaw(npc.yaw_radians);
        let forward = horizontal_forward_from_yaw(npc.yaw_radians);

        for (side_sign, expected_away) in [(1.0, -1.0), (-1.0, 1.0)] {
            let origin = npc.horizontal_pos() + right * side_sign * width * OVERLAP_FRACTION;
            game.player_states[0].body = Some(SpeederRacePlayerBody {
                hull: SpeederRaceHull::new(&game.config.hits, origin, forward),
                speed: forward * 30.0,
                angular_speed: 0.0,
            });

            game.update_avoidance();
            let offset = game.npcs[0]
                .avoidance_offset
                .expect("the NPC should steer away");
            assert_eq!(
                (offset - npc.line_offset).signum(),
                expected_away,
                "player on side {side_sign}"
            );
        }

        let origin = npc.horizontal_pos() + forward * 60.0;
        game.player_states[0].body = Some(SpeederRacePlayerBody {
            hull: SpeederRaceHull::new(&game.config.hits, origin, forward),
            speed: forward * 30.0,
            angular_speed: 0.0,
        });
        game.update_avoidance();
        assert!(game.npcs[0].avoidance_offset.is_none());
    }

    #[test]
    fn test_npc_follows_moving_player_ahead() {
        const AHEAD: f32 = 15.0;
        let mut game = test_race_game();
        game.phase = SpeederRacePhase::Racing;
        game.npcs.truncate(1);
        game.npcs[0].free_body = None;

        let npc = game.npcs[0].clone();
        let forward = horizontal_forward_from_yaw(npc.yaw_radians);
        let origin = npc.horizontal_pos() + forward * AHEAD;
        game.player_states[0].last_pos = Some(Vec3::new(origin.x, npc.pos.y, origin.y));

        let min_speed = game.config.npc_driver.follow_min_speed;
        for (player_speed, followed) in [(min_speed * 2.0, true), (min_speed / 2.0, false)] {
            game.player_states[0].body = Some(SpeederRacePlayerBody {
                hull: SpeederRaceHull::new(&game.config.hits, origin, forward),
                speed: forward * player_speed,
                angular_speed: 0.0,
            });
            game.update_follow_speed_caps();
            assert_eq!(
                game.npcs[0].follow_speed_cap.is_some(),
                followed,
                "speed {player_speed}"
            );
        }
    }

    #[test]
    fn test_npc_rides_beside_player() {
        const SIDE: f32 = 8.0;
        const PLAYER_SPEED: f32 = 40.0;
        let mut game = test_race_game();
        game.phase = SpeederRacePhase::Racing;
        game.npcs.truncate(1);
        game.npcs[0].free_body = None;

        let npc = game.npcs[0].clone();
        let right = horizontal_right_from_yaw(npc.yaw_radians);
        let forward = horizontal_forward_from_yaw(npc.yaw_radians);
        let driver = game.config.npc_driver.clone();
        let hits = game.config.hits.clone();
        let desired_side =
            hits.hull_width + driver.avoid_side_margin + driver.ride_alongside_margin;

        let place_player = |game: &mut SpeederRaceGame, gap_ahead: f32| {
            let origin = npc.horizontal_pos() + right * SIDE + forward * gap_ahead;
            game.player_states[0].last_pos = Some(Vec3::new(origin.x, npc.pos.y, origin.y));
            game.player_states[0].body = Some(SpeederRacePlayerBody {
                hull: SpeederRaceHull::new(&hits, origin, forward),
                speed: forward * PLAYER_SPEED,
                angular_speed: 0.0,
            });

            game.update_follow_speed_caps();
            game.update_avoidance();
        };

        for ahead in [5.0, -5.0] {
            place_player(&mut game, ahead);
            let npc = &game.npcs[0];
            assert_eq!(
                npc.riding_beside.map(|partner| partner.player_index),
                Some(0),
                "ahead {ahead}"
            );

            let offset_shift =
                npc.ride_alongside_offset.expect("the NPC should close up") - npc.line_offset;
            assert!(
                (offset_shift - (SIDE - desired_side)).abs() < 1e-3,
                "ahead {ahead}: {offset_shift}"
            );

            let target_speed = npc
                .riding_beside
                .expect("the NPC should keep level with the player")
                .target_speed;
            match ahead > 0.0 {
                true => assert_eq!(target_speed, f32::INFINITY, "ahead {ahead}"),
                false => {
                    let expected = PLAYER_SPEED
                        + driver.follow_gap_gain * (ahead + driver.ride_alongside_lead);
                    assert!(
                        (target_speed - expected).abs() < 2.0,
                        "ahead {ahead}: {target_speed}"
                    );
                }
            }
            assert!(npc.follow_speed_cap.is_none());
        }

        place_player(&mut game, driver.ride_alongside_range + 1.0);
        assert_eq!(
            game.npcs[0]
                .riding_beside
                .map(|partner| partner.player_index),
            Some(0)
        );

        place_player(&mut game, driver.ride_alongside_release_range + 5.0);
        assert_eq!(game.npcs[0].riding_beside, None);
        assert!(game.npcs[0].ride_alongside_offset.is_none());

        place_player(&mut game, driver.ride_alongside_range + 5.0);
        assert_eq!(game.npcs[0].riding_beside, None);
    }

    #[test]
    fn test_riding_npc_overspeed() {
        let mut game = test_race_game();
        game.npcs[0].free_body = None;
        let top_speed = game.npc_top_speed();
        let driver = game.config.npc_driver.clone();
        let npc = &mut game.npcs[0];
        let own_target_speed = npc.own_target_speed(&driver, top_speed);

        npc.riding_beside = Some(SpeederRaceRidePartner {
            player_index: 0,
            target_speed: own_target_speed * 2.0,
        });
        assert!(
            (npc.target_speed(&driver, top_speed)
                - own_target_speed * (1.0 + driver.ride_alongside_overspeed))
                .abs()
                < 1e-3
        );

        npc.riding_beside = Some(SpeederRaceRidePartner {
            player_index: 0,
            target_speed: own_target_speed / 2.0,
        });
        assert!((npc.target_speed(&driver, top_speed) - own_target_speed / 2.0).abs() < 1e-3);

        npc.riding_beside = None;
        assert_eq!(npc.target_speed(&driver, top_speed), own_target_speed);
    }

    #[test]
    fn test_npcs_do_not_ride_alongside_each_other() {
        const SIDE: f32 = 6.0;
        let mut game = test_race_game();
        game.phase = SpeederRacePhase::Racing;
        game.npcs.truncate(2);
        for npc in &mut game.npcs {
            npc.free_body = None;
        }

        let pace = game.npcs[0].pace;
        game.npcs[1].pace = pace;
        let first_npc = game.npcs[0].clone();
        game.npcs[1].yaw_radians = first_npc.yaw_radians;
        game.npcs[1].pos = first_npc.pos + right_from_yaw(first_npc.yaw_radians) * SIDE;

        game.update_follow_speed_caps();
        game.update_avoidance();
        assert!(game
            .npcs
            .iter()
            .all(|npc| npc.riding_beside.is_none() && npc.ride_alongside_offset.is_none()));
    }

    #[test]
    fn test_snapshot_speed() {
        let mut game = test_race_game();
        game.phase = SpeederRacePhase::Racing;
        let mut errors = Vec::new();
        let mut race_time = Duration::ZERO;

        while race_time < COAST_TEST_SECONDS {
            race_time += SNAPSHOT_PERIOD;
            game.step_npcs(race_time);
            let snapshots: Vec<(Vec3, Vec3, bool)> = game
                .npcs
                .iter()
                .map(|npc| (npc.pos, npc.speed, npc.flight_vertical_speed.is_some()))
                .collect();

            race_time += SNAPSHOT_PERIOD;
            game.step_npcs(race_time);

            for (npc, (pos, speed, was_flying)) in game.npcs.iter().zip(snapshots) {
                if was_flying || npc.flight_vertical_speed.is_some() {
                    continue;
                }

                let coasted = pos + speed * SNAPSHOT_PERIOD.as_secs_f32();
                errors.push((npc.pos - coasted).length());
            }
        }

        errors.sort_by(f32::total_cmp);
        let typical = errors[errors.len() * COAST_ERROR_QUANTILE_PERCENT / 100];
        assert!(typical < MAX_COAST_ERROR, "coasting was off by {typical}");
    }

    fn npc_in_force_trigger(
        mode: SpeederRaceForceTriggerMode,
        offset: Vec3,
        direction: Vec3,
        enabled: bool,
        hop_speed: Option<f32>,
        steps: usize,
    ) -> (SpeederRaceNpcRacer, SpeederRaceNpcRacer) {
        const DRIVE_FIRST: Duration = Duration::from_secs(3);
        const TRIGGER_RADIUS: f32 = 3.0;
        const TRIGGER_MAGNITUDE_PER_MASS: f32 = 60.0;

        let mut game = test_race_game();
        game.phase = SpeederRacePhase::Racing;
        game.step_npcs(DRIVE_FIRST);
        game.npcs.truncate(1);
        game.npcs[0].flight_vertical_speed = hop_speed;

        let before = game.npcs[0].clone();
        let center = before.pos + offset;
        Arc::make_mut(&mut game.config)
            .packet_config
            .force_triggers
            .push(SpeederRaceForceTriggerConfig {
                name: "push".to_string(),
                center: Pos3::from(center),
                radius: TRIGGER_RADIUS,
                mode,
                magnitude_per_mass: TRIGGER_MAGNITUDE_PER_MASS,
                direction: Pos3::from(direction),
                enabled,
            });

        for _ in 0..steps {
            game.step_npcs(game.npc_simulated_time + PHYSICS_STEP);
        }

        (before, game.npcs[0].clone())
    }

    #[test]
    fn test_upward_force_trigger_lifts_npc() {
        const STEPS: usize = 10;
        const HOP_SPEED: f32 = 1.0;

        // An upward push can't lift an NPC off a flat road, so the NPC starts a small hop that the
        // push should carry on
        let (_, after) = npc_in_force_trigger(
            SpeederRaceForceTriggerMode::ConstantDirection,
            Vec3::ZERO,
            Vec3::Y,
            true,
            Some(HOP_SPEED),
            STEPS,
        );
        let (_, disabled) = npc_in_force_trigger(
            SpeederRaceForceTriggerMode::ConstantDirection,
            Vec3::ZERO,
            Vec3::Y,
            false,
            Some(HOP_SPEED),
            STEPS,
        );

        assert!(
            after.flight_vertical_speed.is_some(),
            "the NPC should be in the air"
        );
        assert!(
            disabled.flight_vertical_speed.is_none(),
            "a disabled trigger should not lift the NPC"
        );
        assert!(
            after.pos.y > disabled.pos.y,
            "the pushed NPC is at {}, the other at {}",
            after.pos.y,
            disabled.pos.y
        );
    }

    const TEST_SCRIPT_NAME: &str = "collapse";
    const TEST_TRIGGER_ID: u32 = 7;

    // A trigger whose script turns the trigger off again 1 s after it starts
    fn add_test_script_trigger(config: &mut SpeederRaceStageConfig, center: Vec3) {
        config
            .packet_config
            .script_triggers
            .push(SpeederRaceScriptTriggerConfig {
                name: "ice".to_string(),
                trigger_id: TEST_TRIGGER_ID,
                center: Pos3::from(center),
                radius: 20.0,
                enabled: true,
                script_name: TEST_SCRIPT_NAME.to_string(),
            });
        config.packet_config.scripts.push(SpeederRaceScriptConfig {
            name: TEST_SCRIPT_NAME.to_string(),
            steps: vec![SpeederRaceScriptStep {
                step_type: SpeederRaceScriptStepType::SetScriptTriggerEnabled,
                fire_seconds: 1.0,
                duration_seconds: 0.0,
                target_name: "ice".to_string(),
                pos: Pos3::default(),
                enabled: false,
                animation_id: 0,
                radius: 0.0,
                shake_amplitude: 0.0,
                shake_amplitude_boosting: 0.0,
            }],
            road_closures: Vec::new(),
        });
    }

    #[test]
    fn test_npcs_entering_script_trigger_run_script_once() {
        let mut game = test_race_game_tweaked(&[TEST_PLAYER], test_rng(), |config| {
            add_test_script_trigger(config, Vec3::new(0.0, 0.0, 300.0))
        });
        game.phase = SpeederRacePhase::Racing;

        let mut broadcasts = Vec::new();
        game.step_npcs_at_most(Duration::from_secs(30), usize::MAX, &mut broadcasts);

        assert!(game.npcs.len() > 1, "several NPCs should cross the trigger");
        assert_eq!(broadcasts.len(), 1);
        assert_eq!(game.script_runs.len(), 1);
    }

    #[test]
    fn test_player_report_runs_script_while_trigger_is_enabled() {
        let mut game = test_race_game_tweaked(&[TEST_PLAYER], test_rng(), |config| {
            add_test_script_trigger(config, Vec3::ZERO)
        });
        game.phase = SpeederRacePhase::Racing;

        let first_run = game.run_script_trigger(0, Duration::from_secs(5));
        let while_running = game.run_script_trigger(0, Duration::from_millis(5500));
        let after_disabled = game.run_script_trigger(0, Duration::from_secs(10));
        assert!(first_run.is_some());
        assert!(while_running.is_none(), "the script is still running");
        assert!(
            after_disabled.is_none(),
            "the script turned the trigger off"
        );

        game.script_runs.clear();
        let mut report = update(Vec3::ZERO, Vec3::Z, Vec::new());
        report.script_trigger_id = TEST_TRIGGER_ID;
        game.speeder_moved(TEST_PLAYER, report, Instant::now())
            .expect("the update should be handled");
        assert_eq!(game.script_runs.len(), 1);
    }

    #[test]
    fn test_npc_falls_from_closed_road_to_road_below() {
        const LOWER_ROAD_HEIGHT: f32 = -20.0;
        let mut graph_data = test_course_graph();
        // The branch passes directly under the main road
        let branch_middle = graph_data
            .points
            .iter_mut()
            .find(|point| point.id == BRANCH_MIDDLE)
            .expect("the branch should have a middle point");
        branch_middle.x = 360.0;
        branch_middle.y = LOWER_ROAD_HEIGHT;

        let mut game = test_race_game_on_graph(&[TEST_PLAYER], test_rng(), graph_data, |config| {
            set_branch_fork_weight(config, 0);
            config.packet_config.scripts.clear();
            config.packet_config.countdown_script_name = None;
            add_test_script_trigger(config, Vec3::new(0.0, 500.0, 0.0));
            config.packet_config.scripts[0]
                .road_closures
                .push(SpeederRaceRoadClosure {
                    fire_seconds: 0.0,
                    from: FORK_START,
                    to: FORK_END,
                });
        });
        game.phase = SpeederRacePhase::Racing;
        game.npcs.truncate(1);
        let bridge = edge_index(&game.course.graph, [FORK_START, FORK_END]);
        let is_mid_bridge = |npc: &SpeederRaceNpcRacer| {
            npc.route.graph_edge_at(npc.route_distance) == Some(bridge)
                && (280.0..320.0).contains(&npc.pos.z)
        };
        while !is_mid_bridge(&game.npcs[0]) {
            assert!(game.npc_simulated_time < Duration::from_secs(120));
            game.step_npcs(game.npc_simulated_time + PHYSICS_STEP);
        }
        assert!(
            game.npcs[0].pos.y > 0.0,
            "the road is solid until it closes"
        );

        game.run_script_trigger(0, game.npc_simulated_time);
        game.step_npcs(game.npc_simulated_time + PHYSICS_STEP);
        let npc = &game.npcs[0];
        assert_ne!(npc.route.graph_edge_at(npc.route_distance), Some(bridge));
        assert!(npc.pos.y > 0.0, "the NPC falls instead of jumping down");

        game.step_npcs(game.npc_simulated_time + Duration::from_millis(1500));
        let npc = &game.npcs[0];
        assert!(npc.pos.y < LOWER_ROAD_HEIGHT / 4.0, "{}", npc.pos.y);
    }

    #[test]
    fn test_force_trigger_follows_countdown_script() {
        let step = |fire_seconds: f32, enabled: bool| SpeederRaceScriptStep {
            step_type: SpeederRaceScriptStepType::SetForceTriggerEnabled,
            fire_seconds,
            duration_seconds: 0.0,
            target_name: "push".to_string(),
            pos: Pos3::default(),
            enabled,
            animation_id: 0,
            radius: 0.0,
            shake_amplitude: 0.0,
            shake_amplitude_boosting: 0.0,
        };

        let trigger = SpeederRaceForceTriggerConfig {
            name: "push".to_string(),
            center: Pos3::default(),
            radius: 1.0,
            mode: SpeederRaceForceTriggerMode::ConstantDirection,
            magnitude_per_mass: 1.0,
            direction: Pos3::from(Vec3::Y),
            enabled: false,
        };

        let mut game = test_race_game();
        let config = Arc::make_mut(&mut game.config);
        config.packet_config.countdown_script_name = Some("countdown".to_string());
        config.packet_config.scripts.push(SpeederRaceScriptConfig {
            name: "countdown".to_string(),
            steps: vec![step(20.0, false), step(10.0, true)],
            road_closures: Vec::new(),
        });

        let enabled =
            |seconds: u64| config.force_trigger_enabled(&trigger, Duration::from_secs(seconds));
        assert!(!enabled(5), "the trigger starts disabled");
        assert!(enabled(7), "the step at 10 s turns it on");
        assert!(!enabled(17), "the step at 20 s turns it off");
    }

    #[test]
    fn test_away_force_trigger_pushes_npc() {
        const SIDE_OFFSET: f32 = 2.0;
        let mut game = test_race_game();
        game.step_npcs(Duration::from_secs(3));
        let right = right_from_yaw(game.npcs[0].yaw_radians);

        let (before, after) = npc_in_force_trigger(
            SpeederRaceForceTriggerMode::AwayFromCenter,
            right * SIDE_OFFSET,
            Vec3::Y,
            true,
            None,
            1,
        );

        let right = horizontal_right_from_yaw(before.yaw_radians);
        let sideways_change =
            after.horizontal_speed().dot(right) - before.horizontal_speed().dot(right);
        assert!(
            sideways_change < -0.4,
            "the NPC's sideways speed changed by {sideways_change}"
        );
    }

    #[test]
    fn test_places_at_the_start_follow_the_start_grid() {
        let mut game = test_race_game();
        game.phase = SpeederRacePhase::Racing;
        let player_count = game.player_states.len();
        let racer_count = player_count + game.npcs.len();

        let places = game.places();
        let pole_npc_index = game
            .npcs
            .iter()
            .position(|npc| npc.start_grid_slot_index == 0);
        assert_eq!(
            pole_npc_index.map(|npc_index| places[player_count + npc_index]),
            Some(0)
        );

        assert_eq!(
            places[0] as usize,
            racer_count - 1,
            "the player_state has the last start grid slot"
        );

        let slot = game.player_states[0].start_grid_slot_index;
        game.player_states[0].last_pos = Some(start_grid_world_pos(&game.config, slot));
        assert_eq!(game.places()[0] as usize, racer_count - 1);
    }
}
