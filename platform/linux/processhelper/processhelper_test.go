package main

import "testing"

func TestIsolatedFreezerNames(t *testing.T) {
	if freezeGroupName(20, true) == freezeGroupName(21, true) {
		t.Fatal("different targets must have different freezer groups")
	}
	if !isFreezeGroup("/app.scope/smu_freeze-20", 20) ||
		isFreezeGroup("/app.scope/smu_freeze-20", 21) ||
		!isFreezeGroup("/app.scope/smu_freeze", 21) {
		t.Fatal("incorrect isolated or legacy freezer recognition")
	}
	if freezeGroupName(20, false) != "smu_freeze" {
		t.Fatal("legacy protocol must preserve its group name")
	}
}
