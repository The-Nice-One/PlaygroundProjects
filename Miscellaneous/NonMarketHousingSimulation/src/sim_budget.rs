//! Core housing simulation logic, budgeting, and statistics tracking.

use bevy::prelude::*;

use crate::building_colors::tier_srgb_color;
use crate::components::{ConstructionSite, OwnershipTier};
use crate::events::{BuildOnLotAction, ConvertBuildingAction};
use crate::lot_database::{BinTiers, LotDatabase};
use crate::spatial_grid::BuildingSpatialGrid;

#[derive(Resource, Debug, Clone, Reflect)]
#[reflect(Resource)]
pub struct SimulationBudget {
    pub game_year: u32,
    /// Dollars added to `available` each game year.
    pub annual_base: i64,
    /// Current spendable balance.
    pub available: i64,
    /// Sum of ongoing subsidies committed so far, which are subtracted each year.
    pub annual_costs: i64,
    /// Internal timer, one tick per real-time minute.
    pub year_timer: Timer,
}

impl Default for SimulationBudget {
    fn default() -> Self {
        Self {
            game_year: 2026,
            annual_base: 500_000_000,
            available: 500_000_000,
            annual_costs: 0,
            year_timer: Timer::from_seconds(60.0, TimerMode::Repeating),
        }
    }
}

impl SimulationBudget {
    pub fn can_afford(&self, cost: u64) -> bool {
        self.available >= cost as i64
    }

    pub fn spend(&mut self, one_time: u64) {
        self.available -= one_time as i64;
    }

    pub fn add_annual_cost(&mut self, annual: u64) {
        self.annual_costs += annual as i64;
    }
}

#[derive(Resource, Debug, Clone, Reflect)]
#[reflect(Resource)]
pub struct HousingStats {
    /// Non-market units already present at load time, from `LotDatabase`.
    pub baseline_nonmarket: u32,
    /// Residential units in market-rate buildings available to convert.
    pub baseline_market: u32,
    /// Units added by player conversions.
    pub converted_units: u32,
    /// Units added by player-built housing after construction completes.
    pub built_units: u32,
    /// Units currently under construction.
    pub under_construction: u32,
    /// Physical housing unit shortage. Based on NYC estimates about 250k to 500k.
    pub current_shortage: i64,
}

impl HousingStats {
    pub fn total_nonmarket(&self) -> u32 {
        self.baseline_nonmarket + self.converted_units + self.built_units
    }

    pub fn total_units(&self) -> u32 {
        self.baseline_market + self.baseline_nonmarket + self.converted_units + self.built_units
    }

    pub fn nonmarket_pct(&self) -> f32 {
        let t = self.total_units();
        if t == 0 {
            0.0
        } else {
            self.total_nonmarket() as f32 / t as f32 * 100.0
        }
    }

    /// Calculates global citizen happiness from 0 to 100 based on supply and affordability.
    pub fn happiness(&self) -> f32 {
        let affordability_score = (self.nonmarket_pct() * 4.0).min(100.0);

        let initial_shortage = 350_000.0;
        let supply_score = (1.0
            - (self.current_shortage as f32 / (initial_shortage * 1.2)).clamp(0.0, 1.0))
            * 100.0;

        (supply_score * 0.6 + affordability_score * 0.4).clamp(0.0, 100.0)
    }
}

impl Default for HousingStats {
    fn default() -> Self {
        Self {
            baseline_nonmarket: 0,
            baseline_market: 0,
            converted_units: 0,
            built_units: 0,
            under_construction: 0,
            current_shortage: 350_000,
        }
    }
}

// Systems

/// Advances the game year each real-time minute and settles the annual budget.
pub fn advance_year_system(
    time: Res<Time>,
    mut budget: ResMut<SimulationBudget>,
    mut stats: ResMut<HousingStats>,
    mut lot_db: ResMut<LotDatabase>,
    mut bin_tiers: ResMut<BinTiers>,
    spatial_grid: Res<BuildingSpatialGrid>,
    mut meshes: ResMut<Assets<Mesh>>,
) {
    budget.year_timer.tick(time.delta());
    if !budget.year_timer.just_finished() {
        return;
    }

    budget.game_year += 1;

    let happiness = stats.happiness();
    let federal_bonus = (happiness * 5_000_000.0) as i64;
    budget.available += (budget.annual_base + federal_bonus) - budget.annual_costs;

    let base_growth = 5_000;
    let attraction_growth = (350_000 - stats.current_shortage).max(0) as f32 * 0.04;
    stats.current_shortage += (base_growth as f32 + attraction_growth) as i64;

    let mut finished_bins = Vec::new();
    for (&bin, site) in &lot_db.constructions {
        if budget.game_year >= site.complete_at_year {
            finished_bins.push(bin);
        }
    }

    let converted_col = tier_srgb_color(OwnershipTier::CONVERTED).to_linear();
    for bin in finished_bins {
        if let Some(site) = lot_db.constructions.remove(&bin) {
            stats.built_units += site.units_planned as u32;
            stats.current_shortage = stats
                .current_shortage
                .saturating_sub(site.units_planned as i64);
            stats.under_construction = stats
                .under_construction
                .saturating_sub(site.units_planned as u32);
        }

        lot_db.set_override(bin, OwnershipTier::Converted, &mut bin_tiers);
        spatial_grid.recolor_building(bin, converted_col, &mut meshes);
    }
}

/// Reads `ConvertBuildingAction` messages and converts market-rate buildings.
pub fn process_convert_actions_system(
    mut events: MessageReader<ConvertBuildingAction>,
    mut budget: ResMut<SimulationBudget>,
    mut stats: ResMut<HousingStats>,
    mut lot_db: ResMut<LotDatabase>,
    mut bin_tiers: ResMut<BinTiers>,
    spatial_grid: Res<BuildingSpatialGrid>,
    mut meshes: ResMut<Assets<Mesh>>,
) {
    let converted_col = tier_srgb_color(OwnershipTier::CONVERTED).to_linear();
    for ev in events.read() {
        let Some(lot) = lot_db.get(ev.bin).copied() else {
            warn!("ConvertBuildingAction: BIN {} not found in LotDatabase", ev.bin);
            continue;
        };

        let eff = lot_db.effective_ownership(ev.bin).unwrap_or(lot.ownership);
        if eff != OwnershipTier::Market {
            info!("ConvertBuildingAction: BIN {} is already non-market", ev.bin);
            continue;
        }

        if lot.units_res == 0 {
            info!(
                "ConvertBuildingAction: BIN {} has no residential units",
                ev.bin
            );
            continue;
        }

        let one_time = lot.conversion_one_time_cost();
        let annual = lot.conversion_annual_cost();

        if !budget.can_afford(one_time) {
            info!(
                "ConvertBuildingAction: insufficient budget (need ${one_time}, have ${})",
                budget.available
            );
            continue;
        }

        budget.spend(one_time);
        budget.add_annual_cost(annual);
        stats.converted_units += lot.units_res as u32;
        stats.baseline_market = stats.baseline_market.saturating_sub(lot.units_res as u32);

        lot_db.set_override(ev.bin, OwnershipTier::Converted, &mut bin_tiers);
        spatial_grid.recolor_building(ev.bin, converted_col, &mut meshes);

        info!(
            "Converted BIN {} — {} units, ${one_time} one-time, ${annual}/yr",
            ev.bin, lot.units_res
        );
    }
}

/// Reads `BuildOnLotAction` messages and begins construction on parking lots.
pub fn process_build_actions_system(
    mut events: MessageReader<BuildOnLotAction>,
    mut budget: ResMut<SimulationBudget>,
    mut stats: ResMut<HousingStats>,
    mut lot_db: ResMut<LotDatabase>,
    mut bin_tiers: ResMut<BinTiers>,
    spatial_grid: Res<BuildingSpatialGrid>,
    mut meshes: ResMut<Assets<Mesh>>,
) {
    let construction_col = tier_srgb_color(OwnershipTier::CONSTRUCTION).to_linear();
    for ev in events.read() {
        let Some(lot) = lot_db.get(ev.bin).copied() else {
            continue;
        };

        let eff = lot_db.effective_ownership(ev.bin).unwrap_or(lot.ownership);
        if !eff.is_parking() || lot_db.constructions.contains_key(&ev.bin) {
            info!(
                "BuildOnLotAction: BIN {} is not an available parking lot",
                ev.bin
            );
            continue;
        }

        let one_time = lot.construction_one_time_cost();
        let annual = lot.construction_annual_cost();
        let units = lot.buildable_units();

        if !budget.can_afford(one_time) {
            info!("BuildOnLotAction: insufficient budget for BIN {}", ev.bin);
            continue;
        }

        budget.spend(one_time);
        budget.add_annual_cost(annual);
        stats.under_construction += units as u32;

        let site = ConstructionSite {
            units_planned: units,
            complete_at_year: budget.game_year + 2,
        };
        lot_db.constructions.insert(ev.bin, site);
        lot_db.set_override(ev.bin, OwnershipTier::Construction, &mut bin_tiers);
        spatial_grid.recolor_building(ev.bin, construction_col, &mut meshes);

        info!(
            "Construction started on BIN {} — {} units, ${one_time} one-time",
            ev.bin, units
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_and_housing_stats_calculations() {
        let mut budget = SimulationBudget::default();
        assert!(budget.can_afford(100_000_000));
        budget.spend(100_000_000);
        assert_eq!(budget.available, 400_000_000);

        let mut stats = HousingStats {
            baseline_nonmarket: 100_000,
            baseline_market: 900_000,
            converted_units: 50_000,
            built_units: 50_000,
            under_construction: 0,
            current_shortage: -10_000,
        };
        assert_eq!(stats.total_nonmarket(), 200_000);
        assert_eq!(stats.total_units(), 1_100_000);
        assert!((stats.nonmarket_pct() - (200_000.0 / 1_100_000.0 * 100.0)).abs() < 1e-4);
        // Negative shortage clamps cleanly without u32 underflow or NaN happiness.
        assert_eq!(stats.current_shortage.max(0) as u32, 0);
        assert!((0.0..=100.0).contains(&stats.happiness()));

        stats.current_shortage = 350_000;
        assert!(stats.happiness() < 50.0);
    }
}
