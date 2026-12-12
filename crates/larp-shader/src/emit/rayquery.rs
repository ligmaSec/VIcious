//! The synthetic instructions of [`super::super::sites`](crate::emit::sites) as inline DXIL ray queries
//! (`AllocateRayQuery`, `TraceRayInline`, `Proceed`, `CommittedStatus`), and the counting
//! of the sites with a candidate body (diagnostics builds).
//!
//! The query of a site without a candidate body, under the instruction's lane guard:
//!
//! ```text
//! ray valid (no NaN among t min, t max, origin, direction; t min' <= t max):
//!     q = AllocateRayQuery(flags); TraceRayInline(q, structure, flags, mask, ray from t min')
//!     while Proceed(q) {}      (triangles only, all opaque: no candidate to look at)
//!     hit = CommittedStatus(q) == triangle
//!     t = CommittedRayT(q)    (when an output gives it)
//! else: a miss
//! ```
//!
//! t min' is the site's t min as the host traces from it ([`traced_tmin`]): the title's
//! when it is a positive normal number or +infinity, else +0.
//!
//! A site with a candidate body is a loop the program's own control flow makes
//! ([`sites`]' substitution); each synthetic instruction of it does one step, under its
//! lane guard:
//!
//! ```text
//! E (Trace):          q = AllocateRayQuery(flags); traced = guard and ray valid;
//!                     where traced: TraceRayInline(q, ...)
//! P (Proceed):        flag = traced and Proceed(q)        (in every lane)
//! P' (Candidate):     candidate registers and fields from q's candidate getters -> C
//! J (Commit):         where the decision register holds a commit value:
//!                     CommitNonOpaqueTriangleHit(q)        -> P
//! X' (Committed):     outputs and committed fields from q's committed getters, the
//!                     outputs' values at E where it missed -> X
//! ```

use super::super::sites::{self, Kind, Meaning, RTAS_VIEWS, SLOT_RT_COUNTS, SLOT_RTAS, SAMPLE_DWORDS, SAMPLE_SITES, SAMPLES_AT, SAMPLES_KEPT, SITE_SAMPLES, SPARES, Synthetic, Tmin, USER_RTAS};
use super::{Attr, Bin, Cast, Inst, Lower, Reg, Shader, Term, V, Why, pred};
use crate::native::RootType;

/// What [`Lower::ray_query`] gives.
struct Traced {
    /// Whether it hit (false in lanes it does not run).
    hit: V,
    /// The committed t (0 where it did not hit), when the site gives it.
    t: Option<V>,
}

/// A site's structure and ray ([`Lower::site_ray`]).
struct Ray {
    handle: V,
    tmax: V,
    origin: [V; 3],
    direction: [V; 3],
    /// The t min the host traces from ([`traced_tmin`]).
    tmin: V,
    /// Whether the title's t min is a number, where it comes from a register (a
    /// constant NaN stays in `tmin`, where the order test rejects it).
    tmin_ordered: Option<V>,
    /// As dwords: origin, direction, t min (as traced), t max.
    ray: [V; 8],
}

/// The query of a site with a candidate body, from its trace at E to its committed hit at
/// X' ([`Kind::Trace`]).
pub(super) struct OpenQuery {
    rq: V,
    /// Whether the lane traced (in E's guard, with a valid ray).
    traced: V,
    /// The ray as traced, as dwords: origin, direction, t min, t max.
    ray: [V; 8],
}

impl<'a> Lower<'a> {
    /// A synthetic instruction of [`sites`].
    pub(super) fn synthetic(&mut self, inst: &Inst, b: usize, i: usize, s: Synthetic) -> Result<(), Why> {
        let site = sites::site(s.site).ok_or("a ray-query site not in the table")?;
        match s.kind {
            Kind::Init => {
                let zero = self.s.m.i32(0);
                for k in 0..SPARES {
                    self.write_placed(inst, Reg::V(s.spare + k), zero, None);
                }
                Ok(())
            }
            Kind::Query => {
                let guard = self.guard(b, i)?;
                let q = self.ray_query(inst, s, site, guard)?;
                for &(reg, meaning) in site.outputs {
                    let v = self.output(inst, reg, meaning, q.hit, q.t)?;
                    self.write_placed(inst, Reg::V(reg), v, guard);
                }
                Ok(())
            }
            Kind::Trace => self.ray_trace(inst, b, i, s, site),
            Kind::Proceed => self.ray_proceed(inst, s),
            Kind::Candidate => self.ray_candidate(inst, b, i, s, site),
            Kind::Commit => self.ray_commit(inst, b, i, s, site),
            Kind::Committed => self.ray_committed(inst, b, i, s, site),
        }
    }

    /// The value of output `reg` with this meaning after the query: `hit` and the committed
    /// t (when the site gives it), the register's value at E read from `inst`.
    fn output(&mut self, inst: &Inst, reg: u8, meaning: Meaning, hit: V, t: Option<V>) -> Result<V, Why> {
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

    /// The query of site `s` in the lanes `guard` lets through ([`Traced`]). Ends in a block
    /// of its own (`self.cur`).
    fn ray_query(&mut self, inst: &Inst, s: Synthetic, site: &sites::Site, guard: Option<V>) -> Result<Traced, Why> {
        let Ray { handle, tmax, origin, direction, tmin, tmin_ordered, ray: _ } = self.site_ray(inst, s, site)?;
        let (i1, i32t, f32t, void) = (self.s.t.i1, self.s.t.i32, self.s.t.f32, self.s.t.void);
        let fls = self.s.m.bool(false);
        let no_t = self.s.m.f32(0);
        let gate = self.begin_guarded(guard);
        let c = self.cur;
        let valid = ray_valid(&mut self.s, c, tmin_ordered, tmin, tmax, origin, direction);
        let (trace, walk, done, join) =
            (self.s.m.new_block(), self.s.m.new_block(), self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(c, Term::CondBr(valid, trace, join));
        let flags = self.s.m.i32(site.flags);
        let rq = self.s.op(trace, "allocateRayQuery", Attr::NoUnwind, i32t, 178, &[flags]);
        let mask = self.s.m.i32(site.mask);
        let mut args = vec![rq, handle, flags, mask];
        args.extend(origin);
        args.push(tmin);
        args.extend(direction);
        args.push(tmax);
        self.s.op(trace, "rayQuery_TraceRayInline", Attr::NoUnwind, void, 179, &args);
        self.s.m.terminate(trace, Term::Br(walk));
        // Every candidate is an opaque triangle: nothing to decide between the steps.
        let more = self.s.op(walk, "rayQuery_Proceed.i1", Attr::NoUnwind, i1, 180, &[rq]);
        self.s.m.terminate(walk, Term::CondBr(more, walk, done));
        let status = self.s.op(done, "rayQuery_StateScalar.i32", Attr::ReadOnly, i32t, 184, &[rq]);
        // (COMMITTED_TRIANGLE_HIT)
        let one = self.s.m.i32(1);
        let hit = self.s.m.cmp(done, pred::EQ, status, one);
        // (CommittedRayT)
        let t = site.needs_t().then(|| self.s.op(done, "rayQuery_StateScalar.f32", Attr::ReadOnly, f32t, 200, &[rq]));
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
        Ok(Traced { hit: out[0], t: t.map(|_| out[1]) })
    }

    /// The structure site `s` traces against and its ray, as `inst` (at E) reads them.
    fn site_ray(&mut self, inst: &Inst, s: Synthetic, site: &sites::Site) -> Result<Ray, Why> {
        let k = sites::view_slot(s.site).ok_or("a ray-query site not in the table")?;
        if k >= u32::from(RTAS_VIEWS) {
            return Err("more structure views in a program than structure slots");
        }
        // The structure the site's view names: the host's, bound at `t<SLOT_RTAS + k>`; the
        // user-data dword tells the host which view that is.
        let (slot, dword) = self.rtas_view(site.view)?;
        self.host_word(RootType::Other(USER_RTAS + k), slot, dword);
        let handle = self.s.rtas_handle(SLOT_RTAS + k as u8);
        let mut bits = Vec::with_capacity(8);
        for &r in &site.ray {
            let v = inst.read(Reg::V(r)).ok_or("an unread ray register")?;
            bits.push(self.i32_of(v)?);
        }
        bits[0] = traced_tmax(&mut self.s, self.cur, bits[0]);
        let (tmin_bits, tmin_ordered) = match site.tmin {
            Tmin::Const(f) => (self.s.m.i32(traced_tmin_const(f).to_bits()), None),
            Tmin::Reg { reg, .. } => {
                let v = inst.read(Reg::V(reg)).ok_or("an unread t min register")?;
                let bits = self.i32_of(v)?;
                let (ordered, traced) = traced_tmin(&mut self.s, self.cur, bits);
                (traced, Some(ordered))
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
            tmin_ordered,
            // (as samples keep it: origin, direction, t min, t max)
            ray: [bits[1], bits[2], bits[3], bits[4], bits[5], bits[6], bits[7], bits[0]],
        })
    }

    /// The root parameter slot and table dword of the structure view the scalar load at
    /// `offset` reads (as `Self::view_address` takes it).
    fn rtas_view(&mut self, offset: usize) -> Result<(u8, u32), Why> {
        let at = self
            .x
            .p
            .blocks
            .iter()
            .enumerate()
            .find_map(|(b, block)| block.insts.iter().position(|i| i.machine.offset == offset).map(|i| (b, i)))
            .ok_or("a ray-query site's structure view load is gone")?;
        let a = self.scalar.get(&at).copied().ok_or("an untracked structure view load")?;
        let rp = *self.x.native.layout.get(a.param).ok_or("a structure view not in a table")?;
        if rp.root != RootType::Table || a.dynamic.is_some() || a.offset % 32 != 0 {
            return Err("a structure view not at a fixed place of a table");
        }
        Ok((rp.slot, a.offset / 4))
    }

    /// A site with a candidate body, at E: allocates its query and traces the ray in the
    /// lanes of the guard whose ray is valid; diagnostics builds count them.
    fn ray_trace(&mut self, inst: &Inst, b: usize, i: usize, s: Synthetic, site: &sites::Site) -> Result<(), Why> {
        let guard = self.guard(b, i)?;
        let Ray { handle, tmax, origin, direction, tmin, tmin_ordered, ray } = self.site_ray(inst, s, site)?;
        let (i32t, void) = (self.s.t.i32, self.s.t.void);
        let c = self.cur;
        let flags = self.s.m.i32(site.flags);
        let rq = self.s.op(c, "allocateRayQuery", Attr::NoUnwind, i32t, 178, &[flags]);
        let valid = ray_valid(&mut self.s, c, tmin_ordered, tmin, tmax, origin, direction);
        let traced = match guard {
            Some(g) => self.s.m.bin(c, Bin::And, g, valid),
            None => valid,
        };
        let (trace, join) = (self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(c, Term::CondBr(traced, trace, join));
        let mask = self.s.m.i32(site.mask);
        let mut args = vec![rq, handle, flags, mask];
        args.extend(origin);
        args.push(tmin);
        args.extend(direction);
        args.push(tmax);
        self.s.op(trace, "rayQuery_TraceRayInline", Attr::NoUnwind, void, 179, &args);
        if sites::counted() {
            self.body_count(trace, s, 0);
        }
        self.s.m.terminate(trace, Term::Br(join));
        self.cur = join;
        self.ray_queries.insert(s.site, OpenQuery { rq, traced, ray });
        Ok(())
    }

    /// The query of a site with a candidate body (its [`Kind::Trace`] came first: E
    /// dominates the loop).
    fn open_query(&self, s: Synthetic) -> Result<(V, V, [V; 8]), Why> {
        let q = self.ray_queries.get(&s.site).ok_or("a ray query used before its trace")?;
        Ok((q.rq, q.traced, q.ray))
    }

    /// At the loop head: the proceed flag, 1 where the query has a candidate (in the lanes
    /// that traced), else 0, in every lane; diagnostics builds count the candidates.
    fn ray_proceed(&mut self, inst: &Inst, s: Synthetic) -> Result<(), Why> {
        let (rq, traced, _) = self.open_query(s)?;
        let (i1, i32t) = (self.s.t.i1, self.s.t.i32);
        let c = self.cur;
        let (step, join) = (self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(c, Term::CondBr(traced, step, join));
        let more = self.s.op(step, "rayQuery_Proceed.i1", Attr::NoUnwind, i1, 180, &[rq]);
        let fls = self.s.m.bool(false);
        let mut into = vec![(fls, c), (more, step)];
        if sites::counted() {
            let count = self.s.m.new_block();
            self.s.m.terminate(step, Term::CondBr(more, count, join));
            self.body_count(count, s, 1);
            self.s.m.terminate(count, Term::Br(join));
            into.push((more, count));
        } else {
            self.s.m.terminate(step, Term::Br(join));
        }
        self.cur = join;
        let phi = self.s.m.phi(join, i1);
        self.s.m.set_phi(phi, into);
        let flag = self.s.m.cast(join, Cast::ZExt, phi, i32t);
        self.write_placed(inst, s.proceed(), flag, None);
        Ok(())
    }

    /// The field registers' values from the query's getters (`committed`: the committed
    /// hit's, else the candidate's), in [`sites::Field::slot`] order, in block `c`.
    fn query_fields(&mut self, c: usize, rq: V, committed: bool) -> Vec<V> {
        let i32t = self.s.t.i32;
        // (Candidate / Committed InstanceID, InstanceContributionToHitGroupIndex,
        // InstanceIndex, GeometryIndex, PrimitiveIndex)
        let ops: [(u32, u32); 5] = [(202, 208), (214, 215), (201, 207), (203, 209), (204, 210)];
        let mut out = Vec::with_capacity(ops.len());
        for (slot, &(candidate, commit)) in ops.iter().enumerate() {
            let op = if committed { commit } else { candidate };
            let mut v = self.s.op(c, "rayQuery_StateScalar.i32", Attr::ReadOnly, i32t, op, &[rq]);
            if slot == 3 {
                // (the geometry's word holds its index from bit 8)
                let eight = self.s.m.i32(8);
                v = self.s.m.bin(c, Bin::Shl, v, eight);
            }
            out.push(v);
        }
        out
    }

    /// The triangle's barycentrics (`committed`: the committed hit's), in block `c`.
    fn query_barycentrics(&mut self, c: usize, rq: V, committed: bool) -> [V; 2] {
        let f32t = self.s.t.f32;
        let op = if committed { 194 } else { 193 };
        let (i, j) = (self.s.m.i8(0), self.s.m.i8(1));
        let bi = self.s.op(c, "rayQuery_StateVector.f32", Attr::ReadOnly, f32t, op, &[rq, i]);
        let bj = self.s.op(c, "rayQuery_StateVector.f32", Attr::ReadOnly, f32t, op, &[rq, j]);
        [bi, bj]
    }

    /// The hit kind of a triangle hit: 0xFE front face, 0xFF back face.
    fn hit_kind(&mut self, c: usize, front: V) -> V {
        let (f, k) = (self.s.m.i32(0xFE), self.s.m.i32(0xFF));
        self.s.m.select(c, front, f, k)
    }

    /// At P', under the guard: the candidate registers and the candidate's field registers.
    fn ray_candidate(&mut self, inst: &Inst, b: usize, i: usize, s: Synthetic, site: &sites::Site) -> Result<(), Why> {
        let body = site.body.as_ref().ok_or("a candidate at a site without a body")?;
        let (rq, _, _) = self.open_query(s)?;
        let (i1, f32t) = (self.s.t.i1, self.s.t.f32);
        let guard = self.guard(b, i)?;
        let gate = self.begin_guarded(guard);
        let c = self.cur;
        let zero = self.s.m.i32(0);
        let t = self.s.op(c, "rayQuery_StateScalar.f32", Attr::ReadOnly, f32t, 199, &[rq]);
        let front = self.s.op(c, "rayQuery_StateScalar.i1", Attr::ReadOnly, i1, 191, &[rq]);
        let bary = body
            .candidates
            .iter()
            .any(|o| matches!(o.1, Meaning::BaryI | Meaning::BaryJ))
            .then(|| self.query_barycentrics(c, rq, false));
        let mut regs = Vec::new();
        let mut values = Vec::new();
        for &(reg, meaning) in body.candidates {
            let v = match meaning {
                Meaning::T => self.as_int(t),
                Meaning::HitKind => self.hit_kind(c, front),
                Meaning::Hit | Meaning::Instance => self.s.m.i32(1),
                Meaning::BaryI | Meaning::BaryJ => {
                    let [bi, bj] = bary.ok_or("barycentrics not read")?;
                    self.as_int(if meaning == Meaning::BaryI { bi } else { bj })
                }
                Meaning::Zero => zero,
                Meaning::CommittedTOrEntry => return Err("a candidate register the query cannot give"),
            };
            regs.push(Reg::V(reg));
            values.push((v, zero));
        }
        for (reg, v) in s.candidate_fields().into_iter().zip(self.query_fields(c, rq, false)) {
            regs.push(reg);
            values.push((v, zero));
        }
        let out = self.end_guarded(gate, &values);
        for (reg, v) in regs.into_iter().zip(out) {
            self.write_placed(inst, reg, v, guard);
        }
        Ok(())
    }

    /// At J: `CommitNonOpaqueTriangleHit` where the decision register holds the commit
    /// value, under J's guard; diagnostics builds count the commits.
    fn ray_commit(&mut self, inst: &Inst, b: usize, i: usize, s: Synthetic, site: &sites::Site) -> Result<(), Why> {
        let body = site.body.as_ref().ok_or("a commit at a site without a body")?;
        let (rq, _, _) = self.open_query(s)?;
        let void = self.s.t.void;
        let guard = self.guard(b, i)?;
        let d = inst.read(Reg::V(body.decision)).ok_or("an unread decision register")?;
        let d = self.i32_of(d)?;
        let c = self.cur;
        let (p, value) = match body.commit {
            sites::Commit::Eq(k) => (pred::EQ, k),
            sites::Commit::Ne(k) => (pred::NE, k),
        };
        let want = self.s.m.i32(value);
        let yes = self.s.m.cmp(c, p, d, want);
        let yes = match guard {
            Some(g) => self.s.m.bin(c, Bin::And, g, yes),
            None => yes,
        };
        let (commit, join) = (self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(c, Term::CondBr(yes, commit, join));
        self.s.op(commit, "rayQuery_CommitNonOpaqueTriangleHit", Attr::NoUnwind, void, 182, &[rq]);
        if sites::counted() {
            self.body_count(commit, s, 2);
        }
        self.s.m.terminate(commit, Term::Br(join));
        self.cur = join;
        Ok(())
    }

    /// At X', under the guard: the outputs and the committed field registers from the
    /// committed hit, in lanes that traced; a miss elsewhere. Diagnostics builds count the
    /// hits and keep samples of them.
    fn ray_committed(&mut self, inst: &Inst, b: usize, i: usize, s: Synthetic, site: &sites::Site) -> Result<(), Why> {
        let (rq, traced, ray) = self.open_query(s)?;
        let (i1, i32t, f32t) = (self.s.t.i1, self.s.t.i32, self.s.t.f32);
        let guard = self.guard(b, i)?;
        let c = self.cur;
        let run = match guard {
            Some(g) => self.s.m.bin(c, Bin::And, g, traced),
            None => traced,
        };
        let gate = self.begin_guarded(Some(run));
        let d = self.cur;
        let status = self.s.op(d, "rayQuery_StateScalar.i32", Attr::ReadOnly, i32t, 184, &[rq]);
        // (COMMITTED_TRIANGLE_HIT)
        let one = self.s.m.i32(1);
        let hit = self.s.m.cmp(d, pred::EQ, status, one);
        let t = self.s.op(d, "rayQuery_StateScalar.f32", Attr::ReadOnly, f32t, 200, &[rq]);
        let front = self.s.op(d, "rayQuery_StateScalar.i1", Attr::ReadOnly, i1, 192, &[rq]);
        let needs_bary = site.outputs.iter().any(|o| matches!(o.1, Meaning::BaryI | Meaning::BaryJ));
        let bary = needs_bary.then(|| self.query_barycentrics(d, rq, true));
        let fields = self.query_fields(d, rq, true);
        // (for the samples: the geometry index itself)
        let geometry = self.s.op(d, "rayQuery_StateScalar.i32", Attr::ReadOnly, i32t, 209, &[rq]);
        let (fls, zero, no_t) = (self.s.m.bool(false), self.s.m.i32(0), self.s.m.f32(0));
        let mut values = vec![(hit, fls), (t, no_t), (front, fls), (geometry, zero)];
        values.extend(bary.iter().flatten().map(|&v| (v, no_t)));
        values.extend(fields.iter().map(|&v| (v, zero)));
        let out = self.end_guarded(gate, &values);
        let j = self.cur;
        let (hit, t, front, geometry) = (out[0], self.as_int(out[1]), out[2], out[3]);
        let bary: Vec<V> = out[4..4 + 2 * usize::from(needs_bary)].iter().map(|&v| self.as_int(v)).collect();
        let fields: Vec<V> = out[4 + 2 * usize::from(needs_bary)..].iter().map(|&v| self.s.m.select(j, hit, v, zero)).collect();
        let kind = self.hit_kind(j, front);
        let (mut regs, mut vals) = (Vec::new(), Vec::new());
        for &(reg, meaning) in site.outputs {
            let at_e = |l: &mut Self| -> Result<V, Why> {
                let v = inst.read(Reg::V(reg)).ok_or("an unread output register")?;
                l.i32_of(v)
            };
            let v = match meaning {
                Meaning::Hit | Meaning::Instance => self.s.m.select(j, hit, one, zero),
                Meaning::Zero => zero,
                Meaning::CommittedTOrEntry => {
                    let e = at_e(self)?;
                    self.s.m.select(j, hit, t, e)
                }
                Meaning::HitKind => {
                    let e = at_e(self)?;
                    self.s.m.select(j, hit, kind, e)
                }
                Meaning::BaryI | Meaning::BaryJ => {
                    let e = at_e(self)?;
                    let v = bary[usize::from(meaning == Meaning::BaryJ)];
                    self.s.m.select(j, hit, v, e)
                }
                Meaning::T => return Err("an output the committed hit cannot give"),
            };
            regs.push(Reg::V(reg));
            vals.push(v);
        }
        regs.extend(s.committed_fields());
        vals.extend(fields.iter().copied());
        if sites::counted() {
            let (count, after) = (self.s.m.new_block(), self.s.m.new_block());
            self.s.m.terminate(j, Term::CondBr(hit, count, after));
            self.body_count(count, s, 3);
            self.s.m.terminate(count, Term::Br(after));
            self.cur = after;
            if s.site < SAMPLE_SITES {
                let front = self.s.m.cast(after, Cast::ZExt, front, i32t);
                let [index, id, primitive] = [fields[2], fields[0], fields[4]];
                let geometry = self.s.m.select(after, hit, geometry, zero);
                let none = self.s.m.i32(0);
                let record: Vec<V> =
                    ray.iter().copied().chain([t, index, id, geometry, primitive, front, none, none]).collect();
                self.body_sample(s, hit, &record);
            }
        }
        for (reg, v) in regs.into_iter().zip(vals) {
            self.write_placed(inst, reg, v, guard);
        }
        Ok(())
    }

    /// Adds 1 to cell `cell` of site `s`'s counts, in block `block`.
    fn body_count(&mut self, block: usize, s: Synthetic, cell: u32) {
        let i32t = self.s.t.i32;
        let h = self.s.root_uav_handle(SLOT_RT_COUNTS);
        let (zero, one) = (self.s.m.i32(0), self.s.m.i32(1));
        let byte = self.s.m.i32((s.site * 4 + cell) * 4);
        let iu = self.s.m.undef(i32t);
        self.s.op(block, "atomicBinOp.i32", Attr::NoUnwind, i32t, 78, &[h, zero, byte, iu, iu, one]);
    }

    /// A site with a candidate body, at X': where it hit, the lane's sample ([`SAMPLES_AT`])
    /// if it is among the first: `record` (the ray, the committed hit's t, instance index,
    /// instance ID, geometry, primitive and front face, two dwords 0).
    fn body_sample(&mut self, s: Synthetic, hit: V, record: &[V]) {
        let (i32t, void) = (self.s.t.i32, self.s.t.void);
        let c = self.cur;
        let area = SAMPLES_AT + s.site * SITE_SAMPLES;
        let (take, store, join) = (self.s.m.new_block(), self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(c, Term::CondBr(hit, take, join));
        let h = self.s.root_uav_handle(SLOT_RT_COUNTS);
        let (iu, zero, one, four) = (self.s.m.undef(i32t), self.s.m.i32(0), self.s.m.i32(1), self.s.m.i32(4));
        let counter = self.s.m.i32(area * 4);
        let n = self.s.op(take, "atomicBinOp.i32", Attr::NoUnwind, i32t, 78, &[h, zero, counter, iu, iu, one]);
        let limit = self.s.m.i32(SAMPLES_KEPT);
        let room = self.s.m.cmp(take, pred::IULT, n, limit);
        self.s.m.terminate(take, Term::CondBr(room, store, join));
        let stride = self.s.m.i32(SAMPLE_DWORDS);
        let first = self.s.m.i32(area + 1);
        let at = self.s.m.bin(store, Bin::Mul, n, stride);
        let at = self.s.m.bin(store, Bin::Add, first, at);
        let at = self.s.m.bin(store, Bin::Mul, at, four);
        let (mask, align) = (self.s.m.i8(0xF), self.s.m.i32(4));
        for (q, quad) in record.chunks(4).enumerate() {
            let off = self.s.m.i32(16 * q as u32);
            let byte = self.s.m.bin(store, Bin::Add, at, off);
            let mut args = vec![h, byte, iu];
            args.extend(quad);
            args.extend([mask, align]);
            self.s.op(store, "rawBufferStore.i32", Attr::NoUnwind, void, 140, &args);
        }
        self.s.m.terminate(store, Term::Br(join));
        self.cur = join;
    }
}

/// The t min a query traces from, of a t min the title gives: the title's when it is a
/// positive normal number or +infinity, +0 for any other number, a NaN kept (the ray is
/// invalid, [`ray_valid`]). [`traced_tmin`] computes the same on the GPU.
///
/// The console's walk takes a triangle at `t min <= t` (`sites`' [`Tmin`]) and runs with
/// the program's float mode, which flushes 32-bit denormals (FLOAT_MODE 0xC0, see
/// `lower.rs` `round16`): a denormal t min compares as 0 there, and is +0 here, which a host
/// that keeps denormals would otherwise trace from (and find past a t max of 0, an invalid
/// ray). DXR and Vulkan allow no negative TMin: the result of tracing from one is the
/// driver's. The console's node test reports a triangle behind the origin in a box the ray
/// is inside, so a negative t min there can take a hit up to its distance behind the
/// origin; the host traces from 0 and takes none behind it (departure).
fn traced_tmin_const(f: f32) -> f32 {
    if f.is_nan() || (f > 0.0 && !f.is_subnormal()) { f } else { 0.0 }
}

/// [`traced_tmin_const`] of the t min whose bits are `bits` (an i32), in block `c`: whether
/// it is a number, and the bits of the t min traced from. On the bits: a compare of floats
/// may flush a denormal on the host or not.
fn traced_tmin(s: &mut Shader, c: usize, bits: V) -> (V, V) {
    // Positive normal numbers and +infinity are the bits 0x0080_0000..=0x7F80_0000.
    let (least, span) = (s.m.i32(0x0080_0000), s.m.i32(0x7F80_0000 - 0x0080_0000));
    let above = s.m.bin(c, Bin::Sub, bits, least);
    let kept = s.m.cmp(c, pred::IULE, above, span);
    let zero = s.m.i32(0);
    let traced = s.m.select(c, kept, bits, zero);
    let (magnitude, infinity) = (s.m.i32(0x7FFF_FFFF), s.m.i32(0x7F80_0000));
    let size = s.m.bin(c, Bin::And, bits, magnitude);
    let ordered = s.m.cmp(c, pred::IULE, size, infinity);
    (ordered, traced)
}

/// The t max a query traces to, of a t max the title gives: +0 for zeros and 32-bit
/// denormals (`|bits| < 0x0080_0000`, matching console `FLOAT_MODE 0xC0` flush-to-zero),
/// else the title's value unchanged. Positive normals and +infinity stay ordered against
/// [`traced_tmin`]; negative normals, -infinity, and NaNs are rejected by [`ray_valid`].
///
/// Without flushing subnormal t max before [`ray_valid`] and `TraceRayInline`, a host whose
/// float compare flushes denormals can accept `tmin = +0, tmax = -subnormal` as `0 <= 0`
/// and hand a negative subnormal `TMax < TMin` (or `-0.0`) to DXR/Vulkan traversal.
#[cfg(test)]
fn traced_tmax_const(f: f32) -> f32 {
    if (f.to_bits() & 0x7FFF_FFFF) < 0x0080_0000 { 0.0 } else { f }
}

/// [`traced_tmax_const`] of the t max whose bits are `bits` (an i32), in block `c`.
fn traced_tmax(s: &mut Shader, c: usize, bits: V) -> V {
    let (magnitude, least, zero) = (s.m.i32(0x7FFF_FFFF), s.m.i32(0x0080_0000), s.m.i32(0));
    let size = s.m.bin(c, Bin::And, bits, magnitude);
    let subnormal_or_zero = s.m.cmp(c, pred::IULT, size, least);
    s.m.select(c, subnormal_or_zero, zero, bits)
}

/// Whether the ray is valid (in block `c`): every input ordered (t min's by `tmin_ordered`
/// where it is given), and the t min traced from ([`traced_tmin`]) <= t max traced to
/// ([`traced_tmax`]).
fn ray_valid(s: &mut Shader, c: usize, tmin_ordered: Option<V>, tmin: V, tmax: V, origin: [V; 3], direction: [V; 3]) -> V {
    let mut valid = s.m.cmp(c, pred::OLE, tmin, tmax);
    if let Some(ordered) = tmin_ordered {
        valid = s.m.bin(c, Bin::And, valid, ordered);
    }
    for &v in origin.iter().chain(&direction) {
        let ordered = s.m.cmp(c, pred::ORD, v, v);
        valid = s.m.bin(c, Bin::And, valid, ordered);
    }
    valid
}

#[cfg(test)]
mod tests {
    use super::{traced_tmax_const, traced_tmin_const};

    /// The t min a query traces from: the title's when it is a positive normal number or
    /// +infinity, else +0 (negative numbers, zeros, denormals); a NaN stays (invalid).
    #[test]
    fn traced_tmin_is_the_titles_or_zero() {
        let kept = [f32::MIN_POSITIVE, 1e-3, 0.5, 2.0, f32::MAX, f32::INFINITY];
        for f in kept {
            assert_eq!(traced_tmin_const(f).to_bits(), f.to_bits(), "{f:e}");
        }
        let zeroed = [-1.0, -f32::MIN_POSITIVE, f32::NEG_INFINITY, -0.0, 0.0, f32::from_bits(1), f32::from_bits(0x8000_0001), f32::from_bits(0x007F_FFFF)];
        for f in zeroed {
            assert_eq!(traced_tmin_const(f).to_bits(), 0, "{:#010x}", f.to_bits());
        }
        assert!(traced_tmin_const(f32::NAN).is_nan());
    }

    /// The t max a query traces to: zeros and 32-bit denormals (positive or negative) flush
    /// to +0; all normals, infinities, and NaNs keep their exact bit patterns.
    #[test]
    fn traced_tmax_flushes_subnormals_and_signed_zero() {
        let zeroed = [
            0.0f32,
            -0.0,
            f32::from_bits(0x0000_0001),
            f32::from_bits(0x007F_FFFF),
            f32::from_bits(0x8000_0001),
            f32::from_bits(0x807F_FFFF),
        ];
        for f in zeroed {
            assert_eq!(traced_tmax_const(f).to_bits(), 0, "{:#010x}", f.to_bits());
        }
        let kept = [
            f32::MIN_POSITIVE,
            -f32::MIN_POSITIVE,
            1e-3,
            -1e-3,
            f32::MAX,
            -f32::MAX,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::NAN,
            f32::from_bits(0x7F80_0001),
            f32::from_bits(0xFFC0_0000),
        ];
        for f in kept {
            assert_eq!(traced_tmax_const(f).to_bits(), f.to_bits(), "{:#010x}", f.to_bits());
        }
    }

    /// Mirrors the bit-level GPU lowering in `traced_tmin`, `traced_tmax`, and `ray_valid`
    /// under both FTZ and non-FTZ float compares across every IEEE 754 float class:
    /// - FTZ and non-FTZ compares always agree on ray validity;
    /// - every accepted ray has non-negative, non-subnormal, non-(-0.0), ordered endpoints
    ///   with `traced_tmin <= traced_tmax` (both as f32 and as u32 bits).
    #[test]
    fn traced_extents_are_ftz_invariant_and_ordered_when_valid() {
        let eval_tmin = |bits: u32| -> (bool, u32) {
            let above = bits.wrapping_sub(0x0080_0000);
            let kept = above <= (0x7F80_0000 - 0x0080_0000);
            let traced = if kept { bits } else { 0 };
            let ordered = (bits & 0x7FFF_FFFF) <= 0x7F80_0000;
            (ordered, traced)
        };
        let eval_tmax = |bits: u32| -> u32 {
            if (bits & 0x7FFF_FFFF) < 0x0080_0000 { 0 } else { bits }
        };
        let ftz = |b: u32| -> f32 {
            if (b & 0x7FFF_FFFF) < 0x0080_0000 { 0.0 } else { f32::from_bits(b) }
        };
        let samples: [u32; 19] = [
            0xFF80_0000, // -inf
            (-1.0f32).to_bits(),
            (-f32::MIN_POSITIVE).to_bits(),
            0x807F_FFFF, // largest -subnormal
            0x8000_0001, // smallest -subnormal
            0x8000_0000, // -0.0
            0x0000_0000, // +0.0
            0x0000_0001, // smallest +subnormal
            0x007F_FFFF, // largest +subnormal
            f32::MIN_POSITIVE.to_bits(),
            0.5f32.to_bits(),
            1.0f32.to_bits(),
            2.0f32.to_bits(),
            f32::MAX.to_bits(),
            0x7F80_0000, // +inf
            0x7F80_0001, // +sNaN
            0x7FC0_0000, // +qNaN
            0xFF80_0001, // -sNaN
            0xFFC0_0000, // -qNaN
        ];
        for &tmin_bits in &samples {
            let (tmin_ord, tmin_out) = eval_tmin(tmin_bits);
            assert_eq!(tmin_ord, !f32::from_bits(tmin_bits).is_nan());
            if tmin_ord {
                assert_eq!(tmin_out, traced_tmin_const(f32::from_bits(tmin_bits)).to_bits());
            }
            for &tmax_bits in &samples {
                let tmax_out = eval_tmax(tmax_bits);
                assert_eq!(tmax_out, traced_tmax_const(f32::from_bits(tmax_bits)).to_bits());
                let valid_ieee = tmin_ord && (f32::from_bits(tmin_out) <= f32::from_bits(tmax_out));
                let valid_ftz = tmin_ord && (ftz(tmin_out) <= ftz(tmax_out));
                assert_eq!(
                    valid_ieee, valid_ftz,
                    "FTZ mismatch for tmin={tmin_bits:#010x} tmax={tmax_bits:#010x}"
                );
                if valid_ieee {
                    let tmin_f = f32::from_bits(tmin_out);
                    let tmax_f = f32::from_bits(tmax_out);
                    assert!(!tmin_f.is_nan() && !tmin_f.is_subnormal() && tmin_out != 0x8000_0000);
                    assert!(!tmax_f.is_nan() && !tmax_f.is_subnormal() && tmax_out != 0x8000_0000);
                    assert!(tmin_out >> 31 == 0 && tmax_out >> 31 == 0);
                    assert!(tmin_f <= tmax_f && tmin_out <= tmax_out);
                }
            }
        }
    }

    /// `traced_tmin` and `ray_valid` as emitted, run on the hardware adapter and WARP (those
    /// there are): per t min and t max, whether the ray is valid and the t min traced from.
    #[cfg(windows)]
    #[test]
    #[ignore = "requires a D3D12 device with Shader Model 6.6"]
    fn traced_tmin_and_validity_on_the_gpu() {
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::core::Interface;

        use super::super::super::buffer_tests::gpu::{ONE_AT_A_TIME, buffer, device, transition};
        use super::super::super::{HostShader, UserData, validator};
        use super::{Attr, Cast, Shader, Term, ray_valid, traced_tmax, traced_tmin};
        use crate::native::{HwStage, RootType};

        // Root constants: t min's bits, t max's bits; stores valid (0 or 1), the t min
        // traced from, and the t max traced to, to the root view u0.
        let mut s = Shader::new(false);
        s.threads = Some([1, 1, 1]);
        s.user_data = 4;
        let b = s.entry;
        let (zero, one) = (s.m.i32(0), s.m.i32(1));
        let (i32t, f32t) = (s.t.i32, s.t.f32);
        let ud = s.user_data_handle();
        let out = s.root_uav_handle(0);
        let row = s.op(b, "cbufferLoadLegacy.i32", Attr::ReadOnly, s.t.cbuf_ret, 59, &[ud, zero]);
        let tmin_bits = s.m.extract(b, row, 0);
        let tmax_bits = s.m.extract(b, row, 1);
        let traced_max = traced_tmax(&mut s, b, tmax_bits);
        let tmax = s.m.cast(b, Cast::Bitcast, traced_max, f32t);
        let (ordered, traced) = traced_tmin(&mut s, b, tmin_bits);
        let tmin = s.m.cast(b, Cast::Bitcast, traced, f32t);
        let fzero = s.m.f32(0);
        let (origin, direction) = ([fzero; 3], [fzero, fzero, s.m.f32(1f32.to_bits())]);
        let valid = ray_valid(&mut s, b, Some(ordered), tmin, tmax, origin, direction);
        let valid = s.m.select(b, valid, one, zero);
        let (undef, mask, align) = (s.m.undef(i32t), s.m.i8(7), s.m.i32(4));
        s.op(b, "rawBufferStore.i32", Attr::NoUnwind, s.t.void, 140, &[out, zero, undef, valid, traced, traced_max, zero, mask, align]);
        s.m.terminate(b, Term::Ret);
        let shader = HostShader {
            stage: HwStage::Cs,
            dxil: s.finish(),
            user_data: (0..4).map(|i| UserData { index: i, slot: 0, root: RootType::Constants, dword: i }).collect(),
            samplers: Vec::new(),
            static_samplers: Vec::new(),
            root_cbvs: Vec::new(),
            root_srvs: Vec::new(),
            root_uavs: vec![0],
            root_indexed_views: Vec::new(),
            half_views: Vec::new(),
            half_accesses: 0,
            lds_meetings: [0; 2],
            constant_reads: Vec::new(),
            slot_views: Vec::new(),
            table_cbvs: Vec::new(),
        };
        if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
            let mut copy = shader.dxil.clone();
            v.validate(&mut copy).expect("DXIL validation failed");
        }

        // (t min, t max), including subnormal t max endpoints.
        let bits = f32::from_bits;
        let cases: Vec<(f32, f32)> = vec![
            (-1.0, 10.0),
            (-1.0, -0.5),
            (-1.0, 0.0),
            (-1.0, -0.0),
            (f32::NEG_INFINITY, 1.0),
            (-0.0, 0.0),
            (0.0, 0.0),
            (0.0, bits(1)),
            (0.0, bits(0x8000_0001)),
            (0.0, bits(0x807F_FFFF)),
            (0.0, -f32::MIN_POSITIVE),
            (bits(1), 0.0),
            (bits(1), bits(0x8000_0001)),
            (bits(1), 1.0),
            (bits(0x8000_0001), 1.0),
            (bits(0x007F_FFFF), 1.0),
            (f32::MIN_POSITIVE, bits(0x007F_FFFF)),
            (f32::MIN_POSITIVE, 1.0),
            (0.5, 1.0),
            (1.0, 1.0),
            (2.0, 1.0),
            (0.5, f32::INFINITY),
            (f32::INFINITY, f32::INFINITY),
            (f32::NAN, 10.0),
            (bits(0xFFC0_0000), 1.0),
            (bits(0x7F80_0001), 1.0),
            (0.5, f32::NAN),
            (-1.0, f32::NAN),
        ];
        let want = |(tmin, tmax): (f32, f32)| {
            let traced = traced_tmin_const(tmin);
            let traced_max = traced_tmax_const(tmax);
            let valid = !tmin.is_nan() && traced <= traced_max;
            (u32::from(valid), if tmin.is_nan() { 0 } else { traced.to_bits() }, traced_max.to_bits())
        };

        let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let mut ran = 0;
        for (label, warp) in [("hardware", false), ("warp", true)] {
            let host = match device(warp) {
                Ok(host) => host,
                Err(e) => {
                    eprintln!("no SM 6.6 {label} device ({e}); skipped");
                    continue;
                }
            };
            let (root, pso) = host.compute_pipeline(&shader).unwrap_or_else(|e| panic!("{label}: {e}"));
            let device = &host.device;
            // SAFETY: D3D12 calls on live objects with valid descriptions; the list's
            // resources outlive its execution (waited for below).
            let got: Vec<[u32; 3]> = unsafe {
                let queue: ID3D12CommandQueue = device
                    .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
                    .expect("a queue");
                let alloc: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).expect("an allocator");
                let list: ID3D12GraphicsCommandList =
                    device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).expect("a list");
                let target = buffer(device, 256, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
                let back = buffer(device, 12 * cases.len() as u64, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);
                list.SetComputeRootSignature(&root);
                list.SetPipelineState(&pso);
                list.SetComputeRootUnorderedAccessView(1, target.GetGPUVirtualAddress());
                for (i, &(tmin, tmax)) in cases.iter().enumerate() {
                    let ud = [tmin.to_bits(), tmax.to_bits(), 0, 0];
                    list.SetComputeRoot32BitConstants(0, 4, ud.as_ptr().cast(), 0);
                    list.Dispatch(1, 1, 1);
                    list.ResourceBarrier(&[transition(&target, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                    list.CopyBufferRegion(&back, 12 * i as u64, &target, 0, 12);
                    list.ResourceBarrier(&[transition(&target, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
                }
                list.Close().expect("the list closes");
                queue.ExecuteCommandLists(&[Some(list.cast().expect("a command list"))]);
                let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).expect("a fence");
                queue.Signal(&fence, 1).expect("a signal");
                let start = std::time::Instant::now();
                while fence.GetCompletedValue() < 1 {
                    if let Err(e) = device.GetDeviceRemovedReason() {
                        panic!("{label}: device removed: {e}");
                    }
                    assert!(start.elapsed().as_secs() <= 60, "{label}: the dispatches did not complete");
                    std::thread::yield_now();
                }
                let mut p = std::ptr::null_mut();
                back.Map(0, None, Some(&mut p)).expect("the readback maps");
                let got = std::slice::from_raw_parts(p.cast::<[u32; 3]>(), cases.len()).to_vec();
                back.Unmap(0, None);
                got
            };
            for (&case, got) in cases.iter().zip(got) {
                let (valid, traced, traced_max) = want(case);
                let (tmin, tmax) = (case.0.to_bits(), case.1.to_bits());
                assert_eq!(got[0], valid, "{label}: t min {tmin:#010x}, t max {tmax:#010x}: valid");
                assert_eq!(got[1], traced, "{label}: t min {tmin:#010x}, t max {tmax:#010x}: traced from {:#010x}", got[1]);
                assert_eq!(got[2], traced_max, "{label}: t min {tmin:#010x}, t max {tmax:#010x}: traced to {:#010x}", got[2]);
            }
            ran += 1;
        }
        assert!(ran > 0, "no SM 6.6 device");
    }
}
