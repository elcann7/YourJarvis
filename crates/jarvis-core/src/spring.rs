/// Critically damped spring for smooth macOS-style Dynamic Island morphing (no overshoot jitter).
#[derive(Debug, Clone, Copy)]
pub struct Spring1D {
    pub value: f32,
    pub velocity: f32,
    pub target: f32,
    /// Angular stiffness omega (higher = snappier; ~18-24 feels crisp like Dynamic Island).
    pub omega: f32,
}

impl Spring1D {
    pub fn new(initial: f32, omega: f32) -> Self {
        Self {
            value: initial,
            velocity: 0.0,
            target: initial,
            omega,
        }
    }

    pub fn set_target(&mut self, target: f32) {
        self.target = target;
    }

    /// Analytical critically damped spring step (unconditionally stable at any frame rate).
    pub fn step(&mut self, dt: f32) -> bool {
        let dt = dt.clamp(0.001, 0.05);
        let x = self.value - self.target;
        if x.abs() < 0.08 && self.velocity.abs() < 0.5 {
            self.value = self.target;
            self.velocity = 0.0;
            return false;
        }
        let exp = (-self.omega * dt).exp();
        let c1 = x;
        let c2 = self.velocity + self.omega * x;
        let next_x = (c1 + c2 * dt) * exp;
        let next_v = (c2 - self.omega * (c1 + c2 * dt)) * exp;
        self.value = self.target + next_x;
        self.velocity = next_v;
        true
    }
}
