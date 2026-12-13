//! A rigid placement maps the model's visible shaft to an assembly datum.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{Error, Runner, invalid};

type Vector = [f64; 3];

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Anchor {
    #[default]
    Origin,
    ShaftTip,
    CircularEdge,
    Joint,
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    PositiveX,
    NegativeX,
    PositiveY,
    NegativeY,
    #[default]
    PositiveZ,
    NegativeZ,
}

impl Direction {
    fn vector(self) -> Vector {
        match self {
            Self::PositiveX => [1.0, 0.0, 0.0],
            Self::NegativeX => [-1.0, 0.0, 0.0],
            Self::PositiveY => [0.0, 1.0, 0.0],
            Self::NegativeY => [0.0, -1.0, 0.0],
            Self::PositiveZ => [0.0, 0.0, 1.0],
            Self::NegativeZ => [0.0, 0.0, -1.0],
        }
    }
}

pub(crate) struct Shaft {
    tip: Vector,
    axis: Vector,
    basis: String,
}

impl Shaft {
    pub fn new(base: Vector, axis: Vector, height: f64, basis: &str) -> Option<Self> {
        let axis = unit(axis)?;
        let tip = add_scaled(base, axis, height);
        (height.is_finite() && height > 0.0 && bounded(tip)).then(|| Self {
            tip,
            axis,
            basis: basis.into(),
        })
    }

    pub fn tip(&self) -> Vector {
        self.tip
    }

    pub fn axis(&self) -> Vector {
        self.axis
    }
}

#[derive(Deserialize)]
struct Target {
    origin: Vector,
    z: Vector,
}

pub(crate) struct AssemblyPlacement {
    pub matrix: [f64; 12],
    pub parameters: Value,
    pub shaft: Option<Shaft>,
    pub name: String,
}

pub(crate) struct Request<'a> {
    pub anchor: Anchor,
    pub direction: Direction,
    pub reverse: bool,
    pub clock_deg: f64,
    pub axial_offset_mm: f64,
    pub point: Vector,
    pub edge: &'a [Value],
    pub joint_name: &'a str,
    pub component_name: &'a str,
}

impl Request<'_> {
    pub fn is_default(&self) -> bool {
        self.anchor == Anchor::Origin
            && self.direction == Direction::PositiveZ
            && self.clock_deg == 0.0
            && !self.reverse
            && self.axial_offset_mm == 0.0
            && self.edge.is_empty()
            && self.joint_name.trim().is_empty()
            && self.component_name.trim().is_empty()
    }

    pub fn resolve(self, runner: &mut impl Runner, shaft: Option<Shaft>) -> Result<AssemblyPlacement, Error> {
        let picked = matches!(self.anchor, Anchor::CircularEdge | Anchor::Joint);
        let joint_name = self.joint_name.trim();
        let component_name = self.component_name.trim();
        if component_name.len() > 80 || component_name.chars().any(char::is_control) {
            return Err(invalid("component_name", "use a single name of up to 80 bytes"));
        }
        if !bounded(self.point) {
            return Err(invalid("position", "use finite coordinates within ±100000 mm"));
        }
        if !(-360.0..=360.0).contains(&self.clock_deg) {
            return Err(invalid("placement_clock_deg", "use an angle within ±360 degrees"));
        }
        if !(-10000.0..=10000.0).contains(&self.axial_offset_mm) {
            return Err(invalid("placement_axial_offset_mm", "use an offset within ±10000 mm"));
        }
        if (!picked && (self.reverse || self.axial_offset_mm != 0.0))
            || (picked && (self.point != [0.0; 3] || self.direction != Direction::PositiveZ))
        {
            return Err(invalid(
                "placement",
                "use coordinates or a picked axis, with the fields for that choice",
            ));
        }
        if self.anchor != Anchor::CircularEdge && !self.edge.is_empty() {
            return Err(invalid("placement_edge", "choose Round edge to use a picked edge"));
        }
        if self.anchor != Anchor::Joint && !joint_name.is_empty() {
            return Err(invalid(
                "placement_joint_name",
                "choose Existing joint to use a joint name",
            ));
        }
        if self.anchor != Anchor::Origin && shaft.is_none() {
            return Err(Error::Unsupported(
                "This servo has no modelled shaft tip for alignment. Use Servo model for direct insertion.".into(),
            ));
        }

        let target = match self.anchor {
            Anchor::Origin | Anchor::ShaftTip => Target {
                origin: self.point,
                z: self.direction.vector(),
            },
            Anchor::CircularEdge => edge_target(runner, self.edge)?,
            Anchor::Joint => joint_target(runner, joint_name)?,
        };
        let z = unit(target.z).ok_or_else(|| invalid("target", "the target has no usable axis"))?;
        let z = if self.reverse { z.map(|v| -v) } else { z };
        let point = add_scaled(target.origin, z, self.axial_offset_mm);
        if !bounded(point) {
            return Err(invalid("target", "the resulting position exceeds ±100000 mm"));
        }
        let (source, axis) = shaft.as_ref().map_or(([0.0; 3], [0.0, 0.0, 1.0]), |shaft| {
            (
                if self.anchor == Anchor::Origin {
                    [0.0; 3]
                } else {
                    shaft.tip
                },
                shaft.axis,
            )
        });
        let matrix = mapping(source, basis(axis, 0.0)?, point, basis(z, self.clock_deg)?);
        let parameters = json!({
            "anchor":self.anchor, "shaft_tip_local_mm":shaft.as_ref().map(Shaft::tip),
            "shaft_basis":shaft.as_ref().map(|shaft| &shaft.basis),
            "target_mm":point, "shaft_direction":z, "clock_deg":self.clock_deg,
            "reverse_axis":self.reverse, "axial_offset_mm":self.axial_offset_mm,
            "joint_name":(self.anchor == Anchor::Joint).then_some(joint_name),
            "picked_edge":self.edge.first(), "world_from_model":matrix,
        });
        Ok(AssemblyPlacement {
            matrix,
            parameters,
            shaft,
            name: component_name.into(),
        })
    }
}

fn edge_target(runner: &mut impl Runner, edges: &[Value]) -> Result<Target, Error> {
    let [edge] = edges else {
        return Err(invalid(
            "placement_edge",
            "pick one circular edge or arc on the target solid",
        ));
    };
    if edge["type"] != "edge"
        || !edge["body"]
            .as_str()
            .is_some_and(|name| !name.is_empty() && name.len() <= 256)
        || !(edge["index"].is_u64() || serde_json::from_value::<Vector>(edge["point"].clone()).is_ok_and(bounded))
    {
        return Err(invalid("placement_edge", "use a SolidCraft edge pick"));
    }
    let reply = runner.run("inspect.measure", json!({"items":[edge]}))?;
    let item = &reply["items"][0];
    if !matches!(item["round"].as_str(), Some("circle" | "arc")) {
        return Err(invalid(
            "placement_edge",
            "pick a circular edge or arc on a solid. For a mesh, use a joint or coordinates.",
        ));
    }
    serde_json::from_value(json!({"origin":item["center"],"z":item["axis"]}))
        .map_err(|_| invalid("placement_edge", "could not read the round edge's centre and axis"))
}

fn joint_target(runner: &mut impl Runner, name: &str) -> Result<Target, Error> {
    if name.is_empty() || name.len() > 128 {
        return Err(invalid(
            "placement_joint_name",
            "enter the name of an existing rotary joint",
        ));
    }
    let reply = runner.run("joint.list", json!({"summary":true}))?;
    let joints = reply["joints"]
        .as_array()
        .ok_or_else(|| invalid("host.reply", "missing joint list"))?;
    let mut matches = joints.iter().filter(|joint| joint["name"].as_str() == Some(name));
    let joint = matches
        .next()
        .ok_or_else(|| invalid("placement_joint_name", "no joint has that name"))?;
    if matches.next().is_some() {
        return Err(invalid("placement_joint_name", "more than one joint has that name"));
    }
    if joint["suppressed"] == true || !matches!(joint["type"].as_str(), Some("revolute" | "cylindrical")) {
        return Err(invalid(
            "placement_joint_name",
            "choose an active revolute or cylindrical joint",
        ));
    }
    serde_json::from_value(joint["frame_a"].clone())
        .map_err(|_| invalid("placement_joint_name", "the joint no longer has a world-space frame"))
}

fn bounded(vector: Vector) -> bool {
    vector.into_iter().all(|v| v.abs() <= 100000.0)
}

fn add_scaled(base: Vector, direction: Vector, step: f64) -> Vector {
    std::array::from_fn(|i| base[i] + step * direction[i])
}

fn dot(a: Vector, b: Vector) -> f64 {
    a.into_iter().zip(b).map(|(a, b)| a * b).sum()
}

fn cross(a: Vector, b: Vector) -> Vector {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn unit(vector: Vector) -> Option<Vector> {
    if !bounded(vector) {
        return None;
    }
    let magnitude = dot(vector, vector).sqrt();
    (magnitude > 1e-10).then(|| vector.map(|v| v / magnitude))
}

/// Zero clocking uses projected world X, or Y for an axis nearly parallel to X.
fn basis(z: Vector, angle_deg: f64) -> Result<[Vector; 3], Error> {
    let side = if z[0].abs() > 0.999 {
        [0.0, 1.0, 0.0]
    } else {
        [1.0, 0.0, 0.0]
    };
    let y = unit(cross(z, side)).ok_or_else(|| invalid("direction", "invalid placement basis"))?;
    let x = cross(y, z);
    let (s, c) = angle_deg.to_radians().sin_cos();
    Ok([
        add_scaled(x.map(|v| c * v), y, s),
        add_scaled(y.map(|v| c * v), x, -s),
        z,
    ])
}

fn mapping(source: Vector, from: [Vector; 3], target: Vector, to: [Vector; 3]) -> [f64; 12] {
    let mut result = [0.0; 12];
    for (i, row) in result.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let r: Vector = std::array::from_fn(|j| (0..3).map(|k| to[k][i] * from[k][j]).sum());
        row[..3].copy_from_slice(&r);
        row[3] = target[i] - dot(r, source);
    }
    result
}
