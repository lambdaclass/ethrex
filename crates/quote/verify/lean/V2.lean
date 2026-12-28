/-!
A model of a Uniswap V2 pool on natural numbers, with the contract's rounding. `x` is the reserve
of the token sold, `y` of the token bought, and `k` of every 10 000 sold is
kept after the fee. No library is used.
-/

/-- What the contract pays for `a`. In Lean `n / 0 = 0`. -/
def out (k x y a : Nat) : Nat := k * a * y / (10000 * x + k * a)

/-- With 9970 it is Uniswap's own formula. -/
theorem uniswap (x y a : Nat) : out 9970 x y a = 997 * a * y / (1000 * x + 997 * a) := by
  have hn : 9970 * a * y = 10 * (997 * a * y) := by grind
  have hd : 10000 * x + 9970 * a = 10 * (1000 * x + 997 * a) := by omega
  unfold out
  rw [hn, hd, Nat.mul_div_mul_left _ _ (by decide)]

/-- `out` is the floor: the largest `q` with `q * den ≤ num`. -/
theorem le_out {k x y a q : Nat} (hx : 0 < x) :
    q ≤ out k x y a ↔ q * (10000 * x + k * a) ≤ k * a * y :=
  Nat.le_div_iff_mul_le (by omega)

theorem out_mul_le (k x y a : Nat) : out k x y a * (10000 * x + k * a) ≤ k * a * y :=
  Nat.div_mul_le_self _ _

/-- The pool never runs dry. -/
theorem out_lt {k x y a : Nat} (hx : 0 < x) (hy : 0 < y) : out k x y a < y := by
  unfold out
  rw [Nat.div_lt_iff_lt_mul (by omega), Nat.mul_comm (k * a) y]
  exact Nat.mul_lt_mul_of_pos_left (by omega) hy

/-- `quote` refuses an input that takes the reserve to 2^112 or more. For all others, with the
other reserve below 2^112 as V2 keeps it, the 256-bit path does not overflow and its answer fits
in 128 bits. -/
theorem fits {k x y a : Nat} (hk : k ≤ 10000) (hx : 0 < x) (hy : 0 < y) (hy' : y < 2 ^ 112)
    (ha : x + a < 2 ^ 112) : k * a * y < 2 ^ 256 ∧ out k x y a < 2 ^ 128 := by
  refine ⟨?_, Nat.lt_trans (out_lt hx hy) (Nat.lt_trans hy' (by decide))⟩
  have hka : k * a ≤ 10000 * a := Nat.mul_le_mul_right _ hk
  calc k * a * y ≤ k * a * 2 ^ 112 := Nat.mul_le_mul_left _ (Nat.le_of_lt hy')
    _ < 2 ^ 256 := by omega

/-- `quote` answers `None` where the output is 0. That is just when the numerator is smaller than
the denominator. -/
theorem out_zero {k x y a : Nat} (hx : 0 < x) :
    out k x y a = 0 ↔ k * a * y < 10000 * x + k * a :=
  Nat.div_eq_zero_iff_lt (by omega)

/-- More in never gives less out, up to where `quote` refuses. The route search relies on it. -/
theorem out_mono {k x y a b : Nat} (hx : 0 < x) (h : a ≤ b) : out k x y a ≤ out k x y b := by
  rw [le_out hx]
  have ha := out_mul_le k x y a
  rcases Nat.eq_zero_or_pos y with rfl | hy
  · simp [out]
  have hlt : out k x y a ≤ y := Nat.le_of_lt (out_lt hx hy)
  obtain ⟨d, rfl⟩ := Nat.exists_eq_add_of_le h
  have hd : out k x y a * (k * d) ≤ y * (k * d) := Nat.mul_le_mul_right _ hlt
  generalize out k x y a = q at *
  grind

/-- The product of the reserves never falls. -/
theorem product_grows {k x y a : Nat} (hk : k ≤ 10000) (hx : 0 < x) (hy : 0 < y) :
    x * y ≤ (x + a) * (y - out k x y a) := by
  have hle := Nat.le_of_lt (out_lt (k := k) (a := a) hx hy)
  have ha := out_mul_le k x y a
  obtain ⟨r, hr⟩ := Nat.exists_eq_add_of_le hle
  generalize out k x y a = q at *
  subst hr
  rw [Nat.add_sub_cancel_left]
  have hkr : k * (a * r) ≤ 10000 * (a * r) := Nat.mul_le_mul_right _ hk
  -- `10000 q x ≤ k a r`, so `q x ≤ a r`.
  have key : 10000 * (q * x) ≤ k * (a * r) := by grind
  have : q * x ≤ a * r := by omega
  grind

/-- Two swaps one after the other never pay more than one of both amounts. -/
theorem split {k x y a b : Nat} (hk : k ≤ 10000) (hx : 0 < x) (hy : 0 < y) :
    out k x y a + out k (x + a) (y - out k x y a) b ≤ out k x y (a + b) := by
  rw [le_out hx]
  have hle := Nat.le_of_lt (out_lt (k := k) (a := a) hx hy)
  have h1 := out_mul_le k x y a
  have h2 := out_mul_le k (x + a) (y - out k x y a) b
  obtain ⟨r, hr⟩ := Nat.exists_eq_add_of_le hle
  generalize out k x y a = q at *
  subst hr
  rw [Nat.add_sub_cancel_left] at *
  generalize out k (x + a) r b = p at *
  have hkp : k * (a * p) ≤ 10000 * (a * p) := Nat.mul_le_mul_right _ hk
  grind

/-! The theorems can fail: each is false after a small change to the pool or to the claim. -/

/-- Rounding up instead of down. -/
def up (x y a : Nat) : Nat := (997 * a * y + 1000 * x + 997 * a - 1) / (1000 * x + 997 * a)

/-- The product falls. -/
example : ¬ 1 * 1 ≤ (1 + 1) * (1 - up 1 1 1) := by decide
/-- Two swaps pay more than one. -/
example : ¬ up 1 3 1 + up (1 + 1) (3 - up 1 3 1) 1 ≤ up 1 3 (1 + 1) := by decide
/-- Keeping more than all of it, the product falls. -/
example : ¬ 10000 * 10000 ≤ (10000 + 100) * (10000 - out 10200 10000 10000 100) := by decide
/-- With reserves and inputs up to 128 bits the 256-bit path can overflow. -/
example : ¬ 997 * (2 ^ 128 - 1) * (2 ^ 128 - 1) < 2 ^ 256 := by decide
/-- An answer near 2^128 does come out of such reserves, so the bound on `out` says something. -/
example : 2 ^ 127 < out 9970 1 (2 ^ 128 - 1) (2 ^ 128 - 1) := by decide

#print axioms uniswap
#print axioms out_lt
#print axioms fits
#print axioms out_zero
#print axioms out_mono
#print axioms product_grows
#print axioms split
