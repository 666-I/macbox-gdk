//! Lowers [`sites::Synthetic`] instructions into DXIL 6.5+ inline `RayQuery`
//! (`AllocateRayQuery`, `rayQuery_TraceRayInline`, `rayQuery_Proceed.i1`,
//! `rayQuery_StateScalar`) reading the TLAS directly from Metal's
//! `ResourceDescriptorHeap` via `createHandleFromHeap` + `annotate(16, 0)`.

use super::super::sites::{self, Kind, Meaning, Synthetic, Tmin};
use super::{Lower, Why};
use crate::emit::bitcode::{Attr, Bin, Term, V, pred};
use crate::ir::{Inst, Reg};

/// `RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES` (`0x200`): enables Apple Silicon's
/// hardware triangle-only traversal fast path.
const RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES: u32 = 0x200;

struct Traced {
    hit: V,
    t: Option<V>,
}

struct Ray {
    handle: V,
    tmax: V,
    origin: [V; 3],
    direction: [V; 3],
    tmin: V,
}

impl Lower<'_> {
    /// Lowers a synthetic hardware `RayQuery` instruction emitted by [`sites`].
    pub(super) fn synthetic(
        &mut self,
        inst: &Inst,
        b: usize,
        i: usize,
        s: Synthetic,
    ) -> Result<(), Why> {
        let site = sites::site(s.site).ok_or("a ray-query site not in the table")?;
        match s.kind {
            Kind::Query => {
                let guard = self.guard(b, i)?;
                let q = self.ray_query(inst, site, guard)?;
                for &(reg, meaning) in site.outputs {
                    let v = self.rq_output(inst, reg, meaning, q.hit, q.t)?;
                    self.write(inst, Reg::V(reg), v, guard);
                }
                Ok(())
            }
        }
    }

    fn rq_output(
        &mut self,
        inst: &Inst,
        reg: u8,
        meaning: Meaning,
        hit: V,
        t: Option<V>,
    ) -> Result<V, Why> {
        let (one, zero) = (self.s.m.i32(1), self.s.m.i32(0));
        Ok(match meaning {
            Meaning::Hit => self.s.m.select(self.cur, hit, one, zero),
            Meaning::Zero => zero,
            Meaning::CommittedTOrEntry => {
                let entry = inst.read(Reg::V(reg)).ok_or("an unread committed-t output")?;
                let entry = self.i32_of(entry)?;
                let t = t.ok_or("a committed-t output without the query's t")?;
                let t = self.as_int(t);
                self.s.m.select(self.cur, hit, t, entry)
            }
            _ => return Err("an output a query without a candidate body cannot give"),
        })
    }

    fn ray_query(
        &mut self,
        inst: &Inst,
        site: &sites::Site,
        guard: Option<V>,
    ) -> Result<Traced, Why> {
        let Ray {
            handle,
            tmax,
            origin,
            direction,
            tmin,
        } = self.site_ray(inst, site)?;
        self.s.flags |= super::flags::RAY_QUERY;
        let (i1, i32t, f32t, void) = (self.s.t.i1, self.s.t.i32, self.s.t.f32, self.s.t.void);
        let fls = self.s.m.bool(false);
        let no_t = self.s.m.f32(0);
        let gate = self.begin_guarded(guard);
        let c = self.cur;
        let valid = self.ray_valid(tmin, tmax, origin, direction);
        let (trace, walk, done, join) = (
            self.s.m.new_block(),
            self.s.m.new_block(),
            self.s.m.new_block(),
            self.s.m.new_block(),
        );
        self.s.m.terminate(c, Term::CondBr(valid, trace, join));
        let flags = self.s.m.i32(site.flags | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES);
        let rq = self.s.op(trace, "allocateRayQuery", Attr::NoUnwind, i32t, 178, &[flags]);
        let mask = self.s.m.i32(site.mask);
        let mut args = vec![rq, handle, flags, mask];
        args.extend(origin);
        args.push(tmin);
        args.extend(direction);
        args.push(tmax);
        self.s.op(trace, "rayQuery_TraceRayInline", Attr::NoUnwind, void, 179, &args);
        self.s.m.terminate(trace, Term::Br(walk));
        let more = self.s.op(walk, "rayQuery_Proceed.i1", Attr::NoUnwind, i1, 180, &[rq]);
        self.s.m.terminate(walk, Term::CondBr(more, walk, done));
        let status = self.s.op(done, "rayQuery_StateScalar.i32", Attr::ReadOnly, i32t, 184, &[rq]);
        let one = self.s.m.i32(1);
        let hit = self.s.m.cmp(done, pred::EQ, status, one);
        let t = site
            .needs_t()
            .then(|| self.s.op(done, "rayQuery_StateScalar.f32", Attr::ReadOnly, f32t, 200, &[rq]));
        self.s.m.terminate(done, Term::Br(join));
        self.cur = join;
        let phi = self.s.m.phi(join, i1);
        self.s.m.set_phi(phi, vec![(hit, done), (fls, c)]);
        let mut values = vec![(phi, fls)];
        if let Some(t) = t {
            let phi_t = self.s.m.phi(join, f32t);
            self.s.m.set_phi(phi_t, vec![(t, done), (no_t, c)]);
            values.push((phi_t, no_t));
        }
        let out = self.end_guarded(gate, &values);
        Ok(Traced {
            hit: out[0],
            t: t.map(|_| out[1]),
        })
    }

    fn site_ray(&mut self, inst: &Inst, site: &sites::Site) -> Result<Ray, Why> {
        let at = self
            .x
            .p
            .blocks
            .iter()
            .enumerate()
            .find_map(|(b, block)| {
                block
                    .insts
                    .iter()
                    .position(|i| i.machine.offset == site.view)
                    .map(|i| (b, i))
            })
            .ok_or("a ray-query site's structure view load is gone")?;
        let index = self.heap_index(at, 0, false)?;
        let c = self.cur;
        let false_v = self.s.m.bool(false);
        let raw = self.s.op(
            c,
            "createHandleFromHeap",
            Attr::ReadNone,
            self.s.t.handle,
            218,
            &[index, false_v, false_v],
        );
        // DXIL resource kind 16 = RTAccelerationStructure.
        let handle = self.s.annotate(c, raw, 16, 0);
        self.heap[0] = true;

        let mut bits = Vec::with_capacity(8);
        for &r in &site.ray {
            let v = inst.read(Reg::V(r)).ok_or("an unread ray register")?;
            bits.push(self.i32_of(v)?);
        }
        let tmin_bits = match site.tmin {
            Tmin::Const(f) => self.s.m.i32(f.to_bits()),
            Tmin::Reg { reg, .. } => {
                let v = inst.read(Reg::V(reg)).ok_or("an unread t min register")?;
                self.i32_of(v)?
            }
        };
        bits.push(tmin_bits);
        let x: Vec<V> = bits.iter().map(|&b| self.as_float(b)).collect();
        Ok(Ray {
            handle,
            tmax: x[0],
            origin: [x[1], x[2], x[3]],
            direction: [x[4], x[5], x[6]],
            tmin: x[7],
        })
    }

    fn ray_valid(&mut self, tmin: V, tmax: V, origin: [V; 3], direction: [V; 3]) -> V {
        let c = self.cur;
        let mut valid = self.s.m.cmp(c, pred::OLE, tmin, tmax);
        for &v in origin.iter().chain(&direction) {
            let ordered = self.s.m.cmp(c, pred::ORD, v, v);
            valid = self.s.m.bin(c, Bin::And, valid, ordered);
        }
        valid
    }
}
