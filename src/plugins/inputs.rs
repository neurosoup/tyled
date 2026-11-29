/*
 * Plugin that handles player input and actions.
 */

use std::time::Duration;

use crate::prelude::*;
use bevy::{prelude::*, transform::commands};
use bevy_ecs_tiled::prelude::*;
use bevy_spritesheet_animation::prelude::*;
use leafwing_input_manager::prelude::*;

pub(crate) fn plugin(app: &mut App) {
    app.add_plugins(InputManagerPlugin::<Action>::default());
    app.add_systems(PreUpdate, attach_players_actions);
    app.add_systems(
        Update,
        (
            (handle_characters_input, trigger_pending_parries)
                .chain()
                .in_set(GameplaySet::Input),
            tick_turning,
        )
            .run_if(in_state(RoundPhase::Playing)),
    );
}

/// A pressed parry waiting for its beam to arrive.
#[derive(Component)]
struct PendingParry(Entity);

/// Per-character auto-repeat state driving the tap-vs-hold movement behaviour.
#[derive(Component, Default)]
pub(crate) struct MoveRepeat {
    timer: Timer,
    held_axis: Vec2,
    moving: bool,
}

fn attach_players_actions(
    mut commands: Commands,
    config: Res<GameConfig>,
    players: Query<(Entity, &Player), (Added<Player>, Without<InputMap<Action>>, With<Character>)>,
) {
    for (entity, player) in &players {
        let slide = MovementSlide {
            duration_ms: config.timing.move_repeat_rate_ms,
        };
        if config.controllers.is_bot(player.player_id) {
            commands.entity(entity).insert((
                ActionState::<Action>::default(),
                Bot,
                MoveRepeat::default(),
                slide,
            ));
        } else {
            commands.entity(entity).insert((
                Action::default_input_map(&player),
                MoveRepeat::default(),
                slide,
            ));
        }
    }
}

fn handle_characters_input(
    mut commands: Commands,
    time: Res<Time>,
    config: Res<GameConfig>,
    map_info: Res<MapInfo>,
    claimed_query: Query<&ClaimedTile>,
    beams: Query<(Entity, &GridCoords, &Beam), Without<Character>>,
    mut characters: Query<
        (
            Entity,
            &ActionState<Action>,
            &GridCoords,
            &mut LookDirection,
            &mut MoveRepeat,
            &mut MovementSlide,
            Option<&BeamCharges>,
            Option<&AbilityList>,
            Option<&IsTurning>,
        ),
        (With<Character>, Without<IsKnockedBack>, Without<IsDead>),
    >,
    mut entity_moved_writer: MessageWriter<EntityMoved>,
    mut beam_fired_writer: MessageWriter<BeamFired>,
    mut movement_stopped_writer: MessageWriter<MovementStopped>,
) {
    for (
        entity,
        action_state,
        grid_coords,
        mut look_direction,
        mut move_repeat,
        mut movement_slide,
        beam_charges,
        ability_list,
        turning,
    ) in &mut characters
    {
        if action_state.pressed(&Action::Lock) {
            look_direction.lock();
        } else {
            look_direction.unlock();
        }

        if action_state.just_pressed(&Action::Shoot) {
            if let Some(beam) = find_parryable_beam(
                *grid_coords,
                look_direction.to_grid_coords(),
                entity,
                &beams,
                &map_info,
                &claimed_query,
                config.parry.window_ms,
            ) {
                commands.entity(entity).insert(PendingParry(beam));
            } else {
                let has_charges = beam_charges.map_or(true, |c| !c.is_empty());
                let has_lance = ability_list
                    .is_some_and(|list| list.0.contains(&AbilityDescriptor::Lance));
                if has_charges
                    && resolve_fire(*grid_coords, has_lance, &map_info, &claimed_query).is_some()
                {
                    beam_fired_writer.write(BeamFired {
                        owner: entity,
                        origin: *grid_coords,
                        direction: look_direction.to_grid_coords(),
                    });
                }
            }
        }

        // Released: clear the repeat state so the next press steps immediately. Runs
        // before turn handling so releasing mid-turn leaves no queued step. If a move
        // was in flight, ease its final slide out to rest instead of stopping abruptly.
        let axis = action_state.clamped_axis_pair(&Action::Move);
        if axis == Vec2::ZERO {
            if move_repeat.moving {
                movement_stopped_writer.write(MovementStopped { entity });
            }
            move_repeat.held_axis = Vec2::ZERO;
            move_repeat.moving = false;
            continue;
        }

        let from_rest = move_repeat.held_axis == Vec2::ZERO;

        // On a detected facing change (while unlocked), commit the new facing immediately.
        if let Some(desired) = look_direction.would_look_at(axis) {
            let current_target = turning.map(|t| t.target).or(look_direction.direction);
            if let Some(from) = turning.map(|t| t.from).or(look_direction.direction)
                && Some(desired) != current_target
                && desired != from
            {
                look_direction.direction = Some(desired);
                commands
                    .entity(entity)
                    .insert(IsTurning::new(from, desired, config.timing.turn_step_ms));
                // Turning out of rest turns in place without stepping: hold the step back so a
                // quick release just turns, while continuing to hold starts walking after the
                // delay. While already moving, fall through so mid-run turns keep moving.
                if from_rest {
                    move_repeat.held_axis = axis;
                    move_repeat.timer = Timer::new(
                        Duration::from_millis(config.timing.move_repeat_delay_ms),
                        TimerMode::Once,
                    );
                    continue;
                }
            }
        }

        // Stepping out of rest is immediate (no lag); once moving, every step — including a
        // change of direction — waits for the delay, then repeats at the rate.
        let should_step = if from_rest {
            true
        } else {
            move_repeat.timer.tick(time.delta());
            move_repeat.timer.is_finished()
        };

        if should_step {
            let direction = GridCoords::new(axis.x as i32, axis.y as i32);
            entity_moved_writer.write(EntityMoved {
                entity,
                position: *grid_coords + direction,
            });

            // The slide lasts until the next step is due, so the first tile glides straight
            // into the cruise with no idle gap: the first move out of rest spans the longer
            // delay, later steps run at the shorter repeat rate. Slides are linear; the only
            // easing is the ease-out on stop, applied on release via MovementStopped.
            let base_ms = if move_repeat.moving {
                config.timing.move_repeat_rate_ms
            } else {
                config.timing.move_repeat_delay_ms
            };
            // A cardinal step covers less ground than a diagonal, so shorten its interval by
            // 1/√2 to match the diagonal's apparent (world) speed.
            let interval = if axis.x == 0.0 || axis.y == 0.0 {
                (base_ms as f32 * std::f32::consts::FRAC_1_SQRT_2).round() as u64
            } else {
                base_ms
            };
            *movement_slide = MovementSlide { duration_ms: interval };
            move_repeat.held_axis = axis;
            move_repeat.moving = true;
            move_repeat.timer = Timer::new(Duration::from_millis(interval), TimerMode::Once);
        }
    }
}

// Writes `ParryTriggered` once a pending parry's beam is next to its player.
fn trigger_pending_parries(
    mut commands: Commands,
    map_info: Res<MapInfo>,
    claimed_query: Query<&ClaimedTile>,
    beams: Query<(&GridCoords, &Beam), Without<Character>>,
    characters: Query<
        (
            Entity,
            &GridCoords,
            &LookDirection,
            &PendingParry,
            Has<IsKnockedBack>,
            Has<IsDead>,
        ),
        With<Character>,
    >,
    mut parry_triggered_writer: MessageWriter<ParryTriggered>,
) {
    for (entity, coords, look_direction, pending, knocked_back, dead) in &characters {
        let approach = beams
            .get(pending.0)
            .ok()
            .filter(|_| !knocked_back && !dead)
            .and_then(|(beam_coords, beam)| {
                parry_approach(
                    beam,
                    *beam_coords,
                    *coords,
                    look_direction.to_grid_coords(),
                    entity,
                    &map_info,
                    &claimed_query,
                )
            });
        match approach {
            Some(approach) if !approach.adjacent => continue,
            Some(_) => {
                parry_triggered_writer.write(ParryTriggered {
                    parrier: entity,
                    beam: pending.0,
                });
            }
            None => {}
        }
        commands.entity(entity).remove::<PendingParry>();
    }
}

fn tick_turning(mut commands: Commands, time: Res<Time>, mut turners: Query<(Entity, &mut IsTurning)>) {
    for (entity, mut turning) in &mut turners {
        turning.timer.tick(time.delta());
        if !turning.timer.is_finished() {
            continue;
        }

        if let Some(reached) = turning.remaining.pop_front() {
            turning.from = reached;
        }

        if turning.remaining.is_empty() {
            commands.entity(entity).remove::<IsTurning>();
        } else {
            turning.timer.reset();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::ecs::system::RunSystemOnce;
    use bevy_ecs_tiled::prelude::TilemapSize;

    /// A 4x1 strip with a player at x = 0 waiting for a beam that moves left from x = 2.
    fn pending_world() -> (App, Entity, Entity) {
        let mut app = App::new();
        app.add_message::<ParryTriggered>();
        let mut map_info = MapInfo {
            map_size: TilemapSize::new(4, 1),
            ..default()
        };
        for x in 0..4 {
            map_info
                .ground_entities
                .insert(GridCoords { x, y: 0 }, Entity::PLACEHOLDER);
        }
        app.insert_resource(map_info);
        let shooter = app.world_mut().spawn_empty().id();
        let beam = app
            .world_mut()
            .spawn((
                GridCoords { x: 2, y: 0 },
                Beam {
                    owner: shooter,
                    caster: shooter,
                    direction: GridCoords { x: -1, y: 0 },
                    parries: 0,
                    behavior: BeamBehavior::Straight,
                    step_timer: Timer::from_seconds(0.05, TimerMode::Repeating),
                    awaiting_step: false,
                    just_parried: false,
                },
            ))
            .id();
        let player = app
            .world_mut()
            .spawn((
                Character,
                GridCoords { x: 0, y: 0 },
                LookDirection {
                    direction: Some(Direction::Right),
                    locked: false,
                },
                PendingParry(beam),
            ))
            .id();
        (app, player, beam)
    }

    /// Runs the system once, and returns whether it is still pending and the parry count.
    fn run(app: &mut App, player: Entity) -> (bool, usize) {
        app.world_mut()
            .run_system_once(trigger_pending_parries)
            .unwrap();
        let parries = app
            .world()
            .resource::<Messages<ParryTriggered>>()
            .iter_current_update_messages()
            .count();
        (app.world().get::<PendingParry>(player).is_some(), parries)
    }

    #[test]
    fn a_pending_parry_fires_when_its_beam_is_next_to_the_player() {
        let (mut app, player, beam) = pending_world();
        assert_eq!(run(&mut app, player), (true, 0));

        app.world_mut().get_mut::<GridCoords>(beam).unwrap().x = 1;
        assert_eq!(run(&mut app, player), (false, 1));
    }

    #[test]
    fn leaving_the_beam_line_drops_a_pending_parry() {
        let (mut app, player, _) = pending_world();
        app.world_mut().get_mut::<GridCoords>(player).unwrap().y = 1;
        assert_eq!(run(&mut app, player), (false, 0));
    }

    #[test]
    fn turning_away_drops_a_pending_parry() {
        let (mut app, player, _) = pending_world();
        app.world_mut()
            .get_mut::<LookDirection>(player)
            .unwrap()
            .direction = Some(Direction::Up);
        assert_eq!(run(&mut app, player), (false, 0));
    }
}
