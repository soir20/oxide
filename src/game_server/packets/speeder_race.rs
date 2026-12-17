use num_enum::{IntoPrimitive, TryFromPrimitive};
use packet_serialize::{DeserializePacket, SerializePacket};
use serde::Deserialize;

use crate::game_server::packets::{
    minigame::{MinigameHeader, MinigameOpCode},
    GamePacket, Pos, Pos3,
};

#[derive(Copy, Clone, Debug, PartialEq, Eq, TryFromPrimitive)]
#[repr(i32)]
pub enum SpeederRaceOpCode {
    Admin = 0x1,
    AddSpeeder = 0x2,
    RemoveSpeeder = 0x3,
    Config = 0x4,
    ClientUpdateSpeeder = 0x5,
    ServerUpdateSpeeder = 0x6,
    ClientGameStateChanged = 0x7,
    ServerGameStateChanged = 0x8,
    UpdatePlayerRaceStatus = 0x9,
    BoostPadGroupActivateRequest = 0xa,
    BoostPadGroupActivateResponse = 0xb,
    RunScript = 0xc,
    SpeederList = 0xd,
    SelectSpeeder = 0xe,
    SetMultiplayer = 0xf,
    ResetSpeeder = 0x10,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpeederRaceOptionalEffect(pub Option<u32>);

const SPEEDER_RACE_NO_EFFECT: i32 = -1;

impl SerializePacket for SpeederRaceOptionalEffect {
    fn serialize(&self, buffer: &mut Vec<u8>) {
        self.0
            .and_then(|id| i32::try_from(id).ok())
            .unwrap_or(SPEEDER_RACE_NO_EFFECT)
            .serialize(buffer);
    }
}

impl DeserializePacket for SpeederRaceOptionalEffect {
    fn deserialize(
        cursor: &mut std::io::Cursor<&[u8]>,
    ) -> Result<Self, packet_serialize::DeserializePacketError> {
        Ok(Self(
            u32::try_from(<i32 as DeserializePacket>::deserialize(cursor)?).ok(),
        ))
    }
}

#[derive(SerializePacket, DeserializePacket)]
pub struct SpeederRaceHeader {
    pub minigame_header: MinigameHeader,
    pub sub_op_code: i8,
}

impl SpeederRaceHeader {
    pub fn new(stage_guid: i32, stage_group_guid: i32, op_code: SpeederRaceOpCode) -> Self {
        SpeederRaceHeader {
            minigame_header: MinigameHeader {
                stage_guid,
                sub_op_code: op_code as i32,
                stage_group_guid,
            },
            sub_op_code: op_code as i8,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, TryFromPrimitive)]
#[repr(u32)]
pub enum SpeederRaceServerState {
    WaitingForEncounterInfo = 1,
    WaitingForClientRegistration = 2,
    WaitingForClientsReady = 3,
    WaitingForNpcsReady = 4,
    WaitingForAssetsReady = 5,
    WaitingForPhysicsReady = 6,
    WaitingForFlyOver = 7,
    Countdown = 8,
    Racing = 9,
    RaceFinished = 10,
    GameShutdown = 11,
    GameExit = 12,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, TryFromPrimitive)]
#[repr(u32)]
pub enum SpeederRaceClientState {
    Loaded = 1,
    WaitingForRaceConfig = 2,
    WaitingForSpeeder = 3,
    ClientsReady = 4,
    NpcsReady = 5,
    AssetsReady = 6,
    PhysicsReady = 7,
    FlyOver = 8,
    FlyOverFinished = 9,
    Countdown = 10,
    Racing = 11,
    RaceFinished = 12,
    ResultsScreen = 13,
    GameShutdown = 14,
    GameExit = 15,
}

#[derive(Clone, Debug, SerializePacket, DeserializePacket)]
pub struct SpeederRaceBoostPadDefinition {
    pub name: String,
    pub pad_type: u32,
    pub pos: Pos,
    pub sphere_actor_pos: Pos,
    pub pad_actor_pos: Pos,
    pub pad_actor_up: Pos,
    pub radius: f32,
    pub pad_actor_name: String,
    pub enabled: bool,
    pub unused1: u32,
    pub group_id: u32,
    pub pad_type_activated: u32,
    pub slows_down: bool,
}

#[derive(Clone, Debug, SerializePacket, DeserializePacket)]
pub struct SpeederRaceScriptActor {
    pub name: String,
    pub spawn_asset: String,
    pub unused1: String,
    pub spawn_pos: Pos3,
    pub facing_axis: Pos3,
    pub up_axis: Pos3,
    pub initially_visible: bool,
    pub physics_contact_response: bool,
    pub unused2: f32,
}

#[derive(Clone, Debug, SerializePacket, DeserializePacket)]
pub struct SpeederRaceScriptTrigger {
    pub name: String,
    pub trigger_id: u32,
    pub center: Pos3,
    pub radius: f32,
    pub enabled: bool,
}

#[derive(Clone, Debug, SerializePacket, DeserializePacket, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeederRaceScriptEffect {
    pub name: String,
    pub pos: Pos3,
    pub facing_axis: Pos3,
    pub up_axis: Pos3,
    pub effect_id: u32,
    pub target_actor_name: String,
    pub attach_bone_name: String,
    pub start_playing: bool,
}

#[derive(
    Copy,
    Clone,
    Debug,
    PartialEq,
    Eq,
    TryFromPrimitive,
    IntoPrimitive,
    SerializePacket,
    DeserializePacket,
    Deserialize,
)]
#[repr(u32)]
pub enum SpeederRaceForceTriggerMode {
    ConstantDirection = 1,
    AwayFromCenter = 2,
}

#[derive(Clone, Debug, SerializePacket, DeserializePacket)]
pub struct SpeederRaceForceTrigger {
    pub name: String,
    pub center: Pos3,
    pub radius: f32,
    pub mode: SpeederRaceForceTriggerMode,
    pub magnitude: i32,
    pub unused1: i32,
    pub direction: Pos3,
    pub enabled: bool,
}

#[derive(
    Copy,
    Clone,
    Debug,
    PartialEq,
    Eq,
    TryFromPrimitive,
    IntoPrimitive,
    SerializePacket,
    DeserializePacket,
    Deserialize,
)]
#[repr(u32)]
pub enum SpeederRaceScriptStepType {
    None = 0,
    PlayAnimation = 1,
    SetActorPhysicsContactResponse = 2,
    CameraShake = 3,
    SetScriptTriggerEnabled = 4,
    SetEffectPlaying = 5,
    SetForceTriggerEnabled = 6,
    SetActorVisible = 7,
    Unused8 = 8,
    SetBoostPadEnabled = 9,
}

// The client starts a SetEffectPlaying step's effect without waiting for its particle data to load,
// so the effect only shows if it played in the last minute or so and is still loaded
#[derive(Clone, Debug, SerializePacket, DeserializePacket, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeederRaceScriptStep {
    pub step_type: SpeederRaceScriptStepType,
    pub fire_seconds: f32,
    pub duration_seconds: f32,
    pub target_name: String,
    pub pos: Pos3,
    pub enabled: bool,
    pub animation_id: u32,
    pub radius: f32,
    pub shake_amplitude: f32,
    pub shake_amplitude_boosting: f32,
}

#[derive(Clone, Debug, SerializePacket, DeserializePacket)]
pub struct SpeederRaceScript {
    pub name: String,
    pub steps: Vec<SpeederRaceScriptStep>,
}

#[derive(Clone, Debug, SerializePacket, DeserializePacket)]
pub struct SpeederRaceAssistTier {
    pub unused1: f32,
    pub unused2: f32,
}

#[derive(SerializePacket)]
pub struct SpeederRaceConfig {
    pub header: SpeederRaceHeader,
    pub opponent_count: u32,
    pub unused1: u32,
    pub lap_count: u32,
    pub map_id: u32,
    pub podium_phase_one_seconds: f32,
    pub boost_pads: Vec<SpeederRaceBoostPadDefinition>,
    // Camera animations, one of which the client plays at random before the race.
    // Last one is never picked and used as flyover of the starting track
    pub flyover_animations: Vec<u32>,
    pub flyover_seconds: Vec<f32>,
    pub unused2: Vec<u32>,
    pub script_actors: Vec<SpeederRaceScriptActor>,
    pub script_triggers: Vec<SpeederRaceScriptTrigger>,
    pub script_effects: Vec<SpeederRaceScriptEffect>,
    pub force_triggers: Vec<SpeederRaceForceTrigger>,
    pub scripts: Vec<SpeederRaceScript>,
    pub assist_tiers: Vec<SpeederRaceAssistTier>,
    pub countdown_script_name: String,
    pub unused3: f32,
    pub unused4: f32,
    pub lap_gate_actor: String,
    pub podium_pos: Pos3,
    pub podium_facing_axis: Pos3,
    pub flyover_camera_pos: Pos3,
    pub podium_camera_animation_id: u32,
    pub podium_placement_offsets: Vec<Pos3>,
    pub unused5: Vec<u32>,
    pub lap_gate_pos: Pos3,
    pub unused6: u32,
    pub first_place_sound: String,
    pub other_place_sound: String,
    pub race_sound: String,
}

impl GamePacket for SpeederRaceConfig {
    type Header = MinigameOpCode;

    const HEADER: Self::Header = MinigameOpCode::SpeederRace;
}

#[derive(Clone, Debug, SerializePacket, DeserializePacket)]
pub struct SpeederRaceBoostPreset {
    pub pad_type: u32,
    pub group_activated: bool,
    pub assist_tier: u32,
    pub chain_step: u32,
    pub duration_center_seconds: f32,
    pub duration_edge_seconds: f32,
    pub force_center: f32,
    pub force_edge: f32,
    pub speed_cap_center_kmh: f32,
    pub speed_cap_edge_kmh: f32,
    pub transition_center_seconds: f32,
    pub transition_edge_seconds: f32,
    pub unused1: f32,
    pub unused2: f32,
    pub super_boost: bool,
    pub override_speed_cap: bool,
}

#[derive(Clone, Debug, SerializePacket, DeserializePacket)]
pub struct SpeederRacePhysicsConfig {
    pub collision_file: String,
    pub mass: f32,
    pub center_of_mass: Pos3,
    pub trigger_box_quarter_size: Pos3,
    pub unused1: f32,
    pub unused2: f32,
    pub brake_impulse_cap: f32,
    pub steering_scale: f32,
    pub suspension_anchors: Vec<Pos3>,
    pub unused3: f32,
    pub suspension_stiffness: f32,
    pub suspension_relaxation_damping: f32,
    pub suspension_compression_damping: f32,
    pub corner_rest_len: f32,
    pub center_rest_len: f32,
    pub wheel_travel_cm: f32,
    pub front_wheel_radius: f32,
    pub rear_wheel_radius: f32,
    pub unused4: f32,
    pub top_speed_kmh: f32,
    pub speedometer_max_kmh: f32,
    pub vertical_speed_cap_kmh: f32,
    pub yaw_rate_grounded: f32,
    pub yaw_rate_airborne: f32,
    pub extra_yaw_gain: f32,
    pub extra_yaw_upper_speed_kmh: f32,
    pub extra_yaw_lower_speed_kmh: f32,
    pub gravity: f32,
    pub airborne_righting_strength: f32,
    pub unused5: u32,
    // The client forces its boost key off every frame, so the `boost_key_*` fields have no effect
    pub boost_key_force: f32,
    pub unused6: f32,
    pub unused7: f32,
    pub boost_key_refill_rate: f32,
    pub boost_key_drain_rate: f32,
    pub throttle_ramp_rate: f32,
    pub brake_ramp_rate: f32,
    pub steering_ramp_rate: f32,
    pub gear_table: Vec<Pos3>,
    pub center_forward_friction: f32,
    pub center_forward_friction_sliding: f32,
    pub center_side_friction: f32,
    pub center_side_friction_sliding: f32,
    pub airborne_boost_gravity_throttle: f32,
    pub airborne_boost_gravity_brake: f32,
    pub steer_push_zero: f32,
    pub steer_push_full: f32,
    pub ccd_motion_threshold: f32,
    pub ccd_sphere_radius: f32,
    pub boost_key_slipstream_refill_rate: f32,
    pub boost_key_slipstream_min_speed_kmh: f32,
    pub boost_key_slipstream_min_cos_angle: f32,
    pub boost_key_slipstream_max_distance: f32,
    pub boost_presets: Vec<SpeederRaceBoostPreset>,
    pub contact_push_gain: f32,
    pub speeder_bump_coefficient: f32,
    pub speeder_bump_coefficient_flagged: f32,
    pub speeder_bump_min: f32,
    pub speeder_bump_min_flagged: f32,
    pub contact_spin_gain: f32,
    pub speeder_bump_direction_away: bool,
    pub unused8: f32,
    pub unused9: f32,
    pub unused10: f32,
    pub unused11: f32,
    pub boost_steer_push_full: f32,
    pub boost_steer_push_zero: f32,
    pub boost_center_side_friction: f32,
    pub boost_center_side_friction_sliding: f32,
    pub boost_center_forward_friction: f32,
    pub boost_center_forward_friction_sliding: f32,
    pub boost_steering_ramp_rate: f32,
    pub boost_yaw_rate_grounded: f32,
    pub boost_yaw_rate_airborne: f32,
}

#[derive(Clone, Debug, SerializePacket, DeserializePacket)]
pub struct SpeederRaceCameraConfig {
    pub debug_draw_flag_sets: f32,
    pub debug_draw_flag_rays: f32,
    pub collision_radius: f32,
    pub min_distance: f32,
    pub push_out_rate: f32,
    pub lean_yaw_scale: f32,
    pub lean_yaw_rate: f32,
    pub speed_smoothing_rate: f32,
    pub speed_low: f32,
    pub speed_mid: f32,
    pub speed_high: f32,
    pub look_ahead_low: f32,
    pub look_ahead_mid: f32,
    pub look_ahead_high: f32,
    pub distance_behind_low: f32,
    pub distance_behind_mid: f32,
    pub distance_behind_high: f32,
    pub eye_height_low: f32,
    pub eye_height_mid: f32,
    pub eye_height_high: f32,
    pub distance_rate_high: f32,
    pub distance_rate_boost: f32,
    pub distance_rate_low: f32,
    pub distance_rate_mid: f32,
    pub swing_rate_high: f32,
    pub swing_rate_low: f32,
    pub swing_rate_mid: f32,
    pub swing_rate_airborne: f32,
    pub eye_rise_rate_high: f32,
    pub eye_rise_rate_low: f32,
    pub eye_rise_rate_mid: f32,
    pub eye_lower_rate_high: f32,
    pub eye_lower_rate_low: f32,
    pub eye_lower_rate_mid: f32,
    pub look_blend_airborne: f32,
    pub look_recover_grounded: f32,
    pub look_fall_airborne_per_frame: f32,
    pub upright_penalty_weight: f32,
    pub reverse_scale_target: f32,
    pub reverse_scale_rate: f32,
    pub reverse_scale_return_rate: f32,
    pub boost_shake: f32,
    pub super_boost_shake: f32,
    pub eye_shake_fraction: f32,
    pub shake_decay: f32,
    pub roll_penalty: f32,
    pub impact_shake_threshold: f32,
    pub impact_shake_scale: f32,
    pub impact_decay_rate: f32,
    pub wall_slide_fraction: f32,
    pub pitch_follow: f32,
    pub look_smoothing_samples: u32,
    pub fov: f32,
    pub fov_boost_default: f32,
    pub fov_boost_default_rate: f32,
    pub fov_rate: f32,
    pub fov_activated_pad_boost: f32,
    pub fov_activated_pad_boost_rate: f32,
    pub fov_super_boost: f32,
    pub fov_super_boost_rate: f32,
    pub fov_slowdown_pad: f32,
    pub fov_slowdown_pad_rate: f32,
}

#[derive(Clone, Debug, SerializePacket, DeserializePacket)]
pub struct SpeederRaceAudioConfig {
    pub engine_loop: String,
    pub boost_on_1: String,
    pub boost_on_2: String,
    pub boost_on_3: String,
    pub boost_on_4: String,
    pub boost_off_1: String,
    pub boost_off_2: String,
    pub boost_off_3: String,
    pub boost_off_4: String,
    pub low_pitch_speed_kmh: f32,
    pub normal_pitch_speed_kmh: f32,
    pub high_pitch_speed_kmh: f32,
    pub low_pitch_below_normal: f32,
    pub high_pitch_above_normal: f32,
    pub pitch_wobble_amplitude: f32,
    pub unused1: f32,
    pub pitch_wobble_min_period_millis: f32,
    pub pitch_wobble_max_period_millis: f32,
    pub unused2: String,
    pub unused3: String,
    pub unused4: String,
}

#[derive(Clone, Debug, SerializePacket, DeserializePacket)]
pub struct SpeederRaceTailConfig {
    pub visual_smoothing_rate: f32,
    pub hover_smoothing_rate: f32,
    pub impact_tier_soft: f32,
    pub impact_tier_side: f32,
    pub impact_tier_hard: f32,
    pub driving_effect: i32,
    pub wheel_contact_effect: SpeederRaceOptionalEffect,
    pub driving_boost_effect: i32,
    pub wheel_contact_boost_effect: SpeederRaceOptionalEffect,
    pub boost_activation_effects: Vec<u32>,
    pub boost_activation_group_activated_effect: SpeederRaceOptionalEffect,
    pub ground_effect_fast_default: i32,
    pub ground_effect_fast_snow: i32,
    pub ground_effect_fast_energy: i32,
    pub ground_effect_fast_industrial: i32,
    pub ground_effect_slow_default: SpeederRaceOptionalEffect,
    pub ground_effect_slow_snow: SpeederRaceOptionalEffect,
    pub ground_effect_slow_energy: SpeederRaceOptionalEffect,
    pub ground_effect_slow_industrial: SpeederRaceOptionalEffect,
    pub collision_effect_default: i32,
    pub collision_effect_snow: i32,
    pub collision_effect_energy: i32,
    pub collision_effect_industrial: i32,
    pub unused1: bool,
    pub boost_activation_slowdown_pad_effect: i32,
}

#[derive(Clone, Debug, SerializePacket, DeserializePacket)]
pub struct SpeederRaceSpeederConfig {
    pub vehicle_type: String,
    pub unused1: u32,
    pub texture_alias: String,
    pub actor_file: String,
    pub unused2: String,
    pub unused3: String,
    pub unused4: String,
    pub unused5: String,
    pub model_key: String,
    pub physics: SpeederRacePhysicsConfig,
    pub camera: SpeederRaceCameraConfig,
    pub audio: SpeederRaceAudioConfig,
    pub tail: SpeederRaceTailConfig,
}

#[derive(SerializePacket)]
pub struct SpeederRaceAddSpeeder {
    pub header: SpeederRaceHeader,
    pub is_local: bool,
    pub racer_guid: u64,
    pub speeder: SpeederRaceSpeederConfig,
    pub pos: Pos3,
    pub rot: Pos3,
    pub rider_guid: u64,
}

impl GamePacket for SpeederRaceAddSpeeder {
    type Header = MinigameOpCode;

    const HEADER: Self::Header = MinigameOpCode::SpeederRace;
}

#[derive(SerializePacket, DeserializePacket)]
pub struct SpeederRaceRemoveSpeeder {
    pub header: SpeederRaceHeader,
    pub guid: u64,
}

impl GamePacket for SpeederRaceRemoveSpeeder {
    type Header = MinigameOpCode;

    const HEADER: Self::Header = MinigameOpCode::SpeederRace;
}

#[derive(SerializePacket, DeserializePacket)]
pub struct SpeederRaceServerGameStateChanged {
    pub header: SpeederRaceHeader,
    pub state: u32,
}

impl GamePacket for SpeederRaceServerGameStateChanged {
    type Header = MinigameOpCode;

    const HEADER: Self::Header = MinigameOpCode::SpeederRace;
}

#[derive(SerializePacket, DeserializePacket)]
pub struct SpeederRaceClientGameStateChanged {
    pub state: u32,
}

#[derive(SerializePacket, DeserializePacket)]
pub struct SpeederRaceSelectSpeeder {
    pub item_guid: i32,
}

#[derive(Clone, Debug, SerializePacket, DeserializePacket)]
pub struct SpeederRaceCollision {
    pub guid: u64,
    pub closing_speed: f32,
    pub remaining_lifetime_seconds: f32,
    // Client ignores the collision when true
    pub from_server: bool,
    pub summed_impulse: f32,
    pub bump_response: Pos,
}

#[derive(Clone, Debug, SerializePacket, DeserializePacket)]
pub struct SpeederRaceClientUpdateSpeeder {
    pub guid: u64,
    pub pos: Pos3,
    pub forward: Pos3,
    pub up: Pos3,
    pub speed: Pos3,
    pub angular_speed: Pos3,
    pub steering: f32,
    pub boost_key: bool,
    pub is_throttle_pressed: bool,
    pub is_brake_pressed: bool,
    pub world_contact_started: bool,
    pub boost_timer_seconds: f32,
    pub boost_pad_pulse: bool,
    pub is_boost_from_activated_pad: bool,
    pub last_pad_slowdown: bool,
    pub script_trigger_id: u32,
    pub boost_chain_step: u32,
    pub current_speed_cap_kmh: f32,
    pub collisions: Vec<SpeederRaceCollision>,
    pub uptime_millis: u64,
}

#[derive(SerializePacket)]
pub struct SpeederRaceServerUpdateSpeeder {
    pub header: SpeederRaceHeader,
    pub guid: u64,
    pub pos: Pos3,
    pub forward: Pos3,
    pub up: Pos3,
    pub speed: Pos3,
    pub angular_speed: Pos3,
    pub steering: f32,
    // Client drops a snapshot unless its sequence number is greater than the last accepted one,
    // but still applies its collisions
    pub sequence_number: u64,
    pub boost_key: bool,
    pub is_throttle_pressed: bool,
    pub is_brake_pressed: bool,
    pub boost_chain_step: u32,
    pub collisions: Vec<SpeederRaceCollision>,
    pub current_speed_cap_kmh: f32,
    pub boost_timer_seconds: f32,
    pub boost_pad_pulse: bool,
    pub is_boost_from_activated_pad: bool,
    pub last_pad_slowdown: bool,
    pub unused1: bool,
}

impl GamePacket for SpeederRaceServerUpdateSpeeder {
    type Header = MinigameOpCode;

    const HEADER: Self::Header = MinigameOpCode::SpeederRace;
}

#[allow(dead_code)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, TryFromPrimitive)]
#[repr(u32)]
pub enum SpeederRaceAdminType {
    LoadSpeeder = 1,
    Finish = 2,
    EditGatesOn = 3,
    EditGatesOff = 4,
    ToggleAi = 5,
}

#[allow(dead_code)]
#[derive(SerializePacket, DeserializePacket)]
pub struct SpeederRaceAdmin {
    pub admin_type: u32,
    pub argument: String,
}

#[derive(SerializePacket, DeserializePacket)]
pub struct SpeederRaceBoostPadGroupActivateRequest {
    pub group_id: u32,
}

#[derive(SerializePacket, DeserializePacket)]
pub struct SpeederRaceBoostPadGroupActivateResponse {
    pub header: SpeederRaceHeader,
    pub group_id: u32,
    pub group_activated: bool,
}

impl GamePacket for SpeederRaceBoostPadGroupActivateResponse {
    type Header = MinigameOpCode;

    const HEADER: Self::Header = MinigameOpCode::SpeederRace;
}

#[derive(SerializePacket, DeserializePacket)]
pub struct SpeederRaceRunScript {
    pub header: SpeederRaceHeader,
    pub script_name: String,
}

impl GamePacket for SpeederRaceRunScript {
    type Header = MinigameOpCode;

    const HEADER: Self::Header = MinigameOpCode::SpeederRace;
}

// Stops the client pausing its physics when the player presses the pause key
#[derive(SerializePacket, DeserializePacket)]
pub struct SpeederRaceSetMultiplayer {
    pub header: SpeederRaceHeader,
}

impl GamePacket for SpeederRaceSetMultiplayer {
    type Header = MinigameOpCode;

    const HEADER: Self::Header = MinigameOpCode::SpeederRace;
}

#[derive(Clone, SerializePacket, DeserializePacket)]
pub struct SpeederRaceStatus {
    pub guid: u64,
    pub name: String,
    pub name_id: i32,
    pub unused1: u32,
    pub laps: u32,
    pub unused2: bool,
    pub place_index: u32,
    // While the racer is still racing, the client shows `live_time_seconds + finish_time_seconds`
    // as their time
    pub live_time_seconds: f32,
    pub best_lap_seconds: f32,
    pub finish_time_seconds: f32,
    // Seemingly unused client-side
    pub distance: f32,
    pub unused3: f32,
    pub unused4: Pos,
    pub did_not_finish: bool,
    pub assist_tier: u32,
    pub wrong_way: bool,
    pub minimap_x: f32,
    pub minimap_z: f32,
}

#[derive(SerializePacket)]
pub struct SpeederRaceUpdatePlayerRaceStatus {
    pub header: SpeederRaceHeader,
    pub statuses: Vec<SpeederRaceStatus>,
}

impl GamePacket for SpeederRaceUpdatePlayerRaceStatus {
    type Header = MinigameOpCode;

    const HEADER: Self::Header = MinigameOpCode::SpeederRace;
}

#[derive(Clone, SerializePacket, DeserializePacket)]
pub struct SpeederRaceSpeederListEntry {
    pub item_guid: i32,
    pub config_id: u32,
    pub name: String,
}

#[derive(SerializePacket)]
pub struct SpeederRaceSpeederList {
    pub header: SpeederRaceHeader,
    pub speeders: Vec<SpeederRaceSpeederListEntry>,
}

impl GamePacket for SpeederRaceSpeederList {
    type Header = MinigameOpCode;

    const HEADER: Self::Header = MinigameOpCode::SpeederRace;
}

#[derive(SerializePacket)]
pub struct SpeederRaceResetSpeeder {
    pub header: SpeederRaceHeader,
    pub guid: u64,
    pub pos: Pos3,
    pub rot: Pos3,
}

impl GamePacket for SpeederRaceResetSpeeder {
    type Header = MinigameOpCode;

    const HEADER: Self::Header = MinigameOpCode::SpeederRace;
}
