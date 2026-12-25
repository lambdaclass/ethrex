/-!
A model of a Uniswap V2 pool on natural numbers, with the contract's rounding. `x` is the reserve
of the token sold, `y` of the token bought. No library is used.
-/

/-- What the contract pays for `a`. In Lean `n / 0 = 0`. -/
def out (x y a : Nat) : Nat := 997 * a * y / (1000 * x + 997 * a)

/-- `out` is the floor: the largest `q` with `q * den ≤ num`. -/
theorem le_out {x y a q : Nat} (hx : 0 < x) :
    q ≤ out x y a ↔ q * (1000 * x + 997 * a) ≤ 997 * a * y :=
  Nat.le_div_iff_mul_le (by omega)

theorem out_mul_le (x y a : Nat) : out x y a * (1000 * x + 997 * a) ≤ 997 * a * y :=
  Nat.div_mul_le_self _ _

/-- The pool never runs dry. -/
theorem out_lt {x y a : Nat} (hx : 0 < x) (hy : 0 < y) : out x y a < y := by
  unfold out
  rw [Nat.div_lt_iff_lt_mul (by omega), Nat.mul_comm (997 * a) y]
  exact Nat.mul_lt_mul_of_pos_left (by omega) hy

/-- With reserves as V2 keeps them, below 2^112, and an input below 2^128, the 256-bit path
does not overflow and its answer fits in 128 bits: `quote` is `None` only for a zero. -/
theorem fits {x y a : Nat} (hx : 0 < x) (hy : 0 < y) (hy' : y < 2 ^ 112) (ha : a < 2 ^ 128) :
    997 * a * y < 2 ^ 256 ∧ out x y a < 2 ^ 128 := by
  refine ⟨?_, Nat.lt_trans (out_lt hx hy) (Nat.lt_trans hy' (by decide))⟩
  calc 997 * a * y ≤ 997 * a * 2 ^ 112 := Nat.mul_le_mul_left _ (Nat.le_of_lt hy')
    _ < 2 ^ 256 := by omega

/-- More in never gives less out. The route search relies on it. -/
theorem out_mono {x y a b : Nat} (hx : 0 < x) (h : a ≤ b) : out x y a ≤ out x y b := by
  rw [le_out hx]
  have ha := out_mul_le x y a
  rcases Nat.eq_zero_or_pos y with rfl | hy
  · simp [out]
  have hlt : out x y a ≤ y := Nat.le_of_lt (out_lt hx hy)
  obtain ⟨d, rfl⟩ := Nat.exists_eq_add_of_le h
  have hd : out x y a * (997 * d) ≤ y * (997 * d) := Nat.mul_le_mul_right _ hlt
  generalize out x y a = q at *
  grind

/-- The product of the reserves never falls. -/
theorem product_grows {x y a : Nat} (hx : 0 < x) (hy : 0 < y) :
    x * y ≤ (x + a) * (y - out x y a) := by
  have hle := Nat.le_of_lt (out_lt (a := a) hx hy)
  have ha := out_mul_le x y a
  obtain ⟨r, hr⟩ := Nat.exists_eq_add_of_le hle
  generalize out x y a = q at *
  subst hr
  rw [Nat.add_sub_cancel_left]
  -- `1000 q x ≤ 997 a r`, so `q x ≤ a r`.
  have key : 1000 * (q * x) ≤ 997 * (a * r) := by grind
  have : q * x ≤ a * r := by omega
  grind

/-- Two swaps one after the other never pay more than one of both amounts. -/
theorem split {x y a b : Nat} (hx : 0 < x) (hy : 0 < y) :
    out x y a + out (x + a) (y - out x y a) b ≤ out x y (a + b) := by
  rw [le_out hx]
  have hle := Nat.le_of_lt (out_lt (a := a) hx hy)
  have h1 := out_mul_le x y a
  have h2 := out_mul_le (x + a) (y - out x y a) b
  obtain ⟨r, hr⟩ := Nat.exists_eq_add_of_le hle
  generalize out x y a = q at *
  subst hr
  rw [Nat.add_sub_cancel_left] at *
  generalize out (x + a) r b = p at *
  grind

/-! The theorems can fail: each is false after a small change to the pool or to the claim. -/

/-- Rounding up instead of down. -/
def up (x y a : Nat) : Nat := (997 * a * y + 1000 * x + 997 * a - 1) / (1000 * x + 997 * a)

/-- The product falls. -/
example : ¬ 1 * 1 ≤ (1 + 1) * (1 - up 1 1 1) := by decide
/-- Two swaps pay more than one. -/
example : ¬ up 1 3 1 + up (1 + 1) (3 - up 1 3 1) 1 ≤ up 1 3 (1 + 1) := by decide
/-- Keeping 1004 of 1000 after the fee, the product falls. -/
example : ¬ 10000 * 10000 ≤ (10000 + 10) * (10000 - 1004 * 10 * 10000 / (1000 * 10000 + 1004 * 10)) := by
  decide
/-- With reserves up to 128 bits the 256-bit path can overflow. -/
example : ¬ 997 * (2 ^ 128 - 1) * (2 ^ 128 - 1) < 2 ^ 256 := by decide
/-- An answer near 2^128 does come out of such reserves, so the bound on `out` says something. -/
example : 2 ^ 127 < out 1 (2 ^ 128 - 1) (2 ^ 128 - 1) := by decide

#print axioms out_lt
#print axioms fits
#print axioms out_mono
#print axioms product_grows
#print axioms split
