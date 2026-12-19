use std::io::Write;

use moo::platform::compute::{ComputeEngine, SimConfig};
use moo::simulation::Simulation;

const H: f32 = 25.0;

/// Between the density one unit-mass particle gives itself (1.0e-4) and the density of a pair
/// 10 apart (1.6e-4). Pressure then appears only if the density pass finds the neighbor, and it
/// moves the particles only if the force pass finds it too.
const RHO0: f32 = 1.2e-4;

#[derive(Clone, Copy)]
struct Particle {
    pos: [f32; 3],
    vel: [f32; 3],
}

fn gpu() -> Option<(wgpu::Device, wgpu::Queue)> {
    let adapter = pollster::block_on(wgpu::Instance::default().request_adapter(
        &wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            ..Default::default()
        },
    ));
    match adapter {
        Ok(_) => Some(pollster::block_on(Simulation::init_headless())),
        Err(err @ wgpu::RequestAdapterError::NotFound { .. }) => {
            // The test harness hides `eprintln!` output of passing tests, but not direct writes.
            #[expect(clippy::explicit_write)]
            writeln!(std::io::stderr(), "SKIPPED GPU test: {err}").unwrap();
            None
        }
        Err(err) => panic!("GPU adapter request failed: {err}"),
    }
}

/// Steps unit-mass particles, initially at rest, and returns their state after each step.
fn simulate(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    positions: &[[f64; 3]],
    steps: u64,
) -> Vec<Vec<Particle>> {
    let errors = device.push_error_scope(wgpu::ErrorFilter::Validation);

    let q = positions.as_flattened();
    let mut engine = pollster::block_on(ComputeEngine::new(device, positions.len() as u32));
    engine.write_state(queue, q, &vec![0.0; q.len()], &vec![1.0; q.len()]);
    engine.write_params(
        queue,
        SimConfig {
            dt: 0.005,
            h: H,
            rho0: RHO0,
            // Soft enough that a step barely changes the spacing, so each step pushes equally.
            stiffness: 0.01,
            viscosity: 0.0,
            mouse_pos: [0.0, 0.0],
            mouse_pressed: false,
        },
    );

    let size = engine.current_buffer().size();
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("Readback"),
        size: size * steps,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    for step in 0..steps {
        engine.step(device, queue);
        let mut encoder = device.create_command_encoder(&Default::default());
        encoder.copy_buffer_to_buffer(engine.current_buffer(), 0, &readback, size * step, size);
        queue.submit([encoder.finish()]);
    }

    if let Some(err) = pollster::block_on(errors.pop()) {
        panic!("wgpu validation error: {err}");
    }

    readback.map_async(wgpu::MapMode::Read, .., |mapped| {
        mapped.expect("Failed to map the readback buffer")
    });
    device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("Failed to wait for the GPU");

    let bytes = readback.get_mapped_range(..).expect("Buffer is not mapped");
    bytemuck::pod_collect_to_vec::<u8, [f32; 8]>(&bytes)
        .chunks(positions.len())
        .map(|particles| {
            particles
                .iter()
                .map(|&[x, y, z, _, vx, vy, vz, _]| Particle {
                    pos: [x, y, z],
                    vel: [vx, vy, vz],
                })
                .collect()
        })
        .collect()
}

/// Outward velocity that pressure gives each particle of a pair 10 apart, in each of two steps.
fn pressure_kicks(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    axis: usize,
    center: f64,
) -> [[f32; 2]; 2] {
    let mut pair = [[10.0; 3]; 2];
    pair[0][axis] = center - 5.0;
    pair[1][axis] = center + 5.0;

    // Subtracting the motion of a lone particle leaves only the interaction.
    let free = simulate(device, queue, &[[10.0; 3]], 2);
    let pushed = simulate(device, queue, &pair, 2);
    let gained = [0, 1].map(|step| {
        [
            free[step][0].vel[axis] - pushed[step][0].vel[axis],
            pushed[step][1].vel[axis] - free[step][0].vel[axis],
        ]
    });
    [gained[0], [0, 1].map(|i| gained[1][i] - gained[0][i])]
}

#[test]
fn compressed_pair_repels() {
    let Some((device, queue)) = gpu() else { return };

    // Cells are `H` wide with a boundary at 0.
    let (same_cell, adjacent_cells) = (10.0, 0.0);

    let reference = pressure_kicks(&device, &queue, 0, same_cell)[0][0];
    assert!(
        reference > 0.1,
        "pressure should push a compressed pair apart, got {reference}"
    );

    // Direction, cell boundaries and the swapped buffers of the second step must not matter.
    for axis in 0..3 {
        for center in [same_cell, adjacent_cells] {
            let kicks = pressure_kicks(&device, &queue, axis, center);
            assert!(
                kicks
                    .as_flattened()
                    .iter()
                    .all(|kick| (kick / reference - 1.0).abs() < 0.01),
                "axis {axis}, pair centered at {center}: \
                 expected every push to be {reference}, got {kicks:?}"
            );
        }
    }
}

#[test]
fn single_particle_falls_freely() {
    let Some((device, queue)) = gpu() else { return };

    let Particle { pos, vel } = simulate(&device, &queue, &[[5.0, 0.0, 0.0]], 1)[0][0];

    assert_eq!([pos[0], pos[2]], [5.0, 0.0]);
    assert_eq!([vel[0], vel[2]], [0.0, 0.0]);
    assert!(pos[1] < 0.0 && vel[1] < 0.0, "pos = {pos:?}, vel = {vel:?}");
}
