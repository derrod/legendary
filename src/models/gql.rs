//! GraphQL models.
//!
//! Port of legendary/models/gql.py.

use serde::{Deserialize, Serialize};

pub const UPLAY_CODES_QUERY: &str = r"
query partnerIntegrationQuery($accountId: String!) {
  PartnerIntegration {
    accountUplayCodes(accountId: $accountId) {
      epicAccountId
      gameId
      uplayAccountId
      regionCode
      redeemedOnUplay
      redemptionTimestamp
    }
  }
}
";

pub const UPLAY_REDEEM_QUERY: &str = r"
mutation redeemAllPendingCodes($accountId: String!, $uplayAccountId: String!) {
  PartnerIntegration {
    redeemAllPendingCodes(accountId: $accountId, uplayAccountId: $uplayAccountId) {
      data {
        epicAccountId
        uplayAccountId
        redeemedOnUplay
        redemptionTimestamp
      }
      success
    }
  }
}
";

pub const UPLAY_CLAIM_QUERY: &str = r"
mutation claimUplayCode($accountId: String!, $uplayAccountId: String!, $gameId: String!) {
  PartnerIntegration {
    claimUplayCode(
      accountId: $accountId
      uplayAccountId: $uplayAccountId
      gameId: $gameId
    ) {
      data {
        assignmentTimestam
        epicAccountId
        epicEntitlement {
          entitlementId
          catalogItemId
          entitlementName
          country
        }
        gameId
        redeemedOnUplay
        redemptionTimestamp
        regionCode
        uplayAccountId
      }
      success
    }
  }
}
";

pub const EGL_GAME_ACHIEVEMENTS_QUERY: &str = r"
query Achievement($sandboxId: String!, $locale: String!) {
  Achievement {
    productAchievementsRecordBySandbox(sandboxId: $sandboxId, locale: $locale) {
      sandboxId
      totalAchievements
      totalProductXP
      achievementSets {
        achievementSetId
        isBase
        totalAchievements
        totalXP
      }
      platinumRarity {
        percent
      }
      achievements {
        achievement {
          name
          hidden
          isBase
          unlockedDisplayName
          lockedDisplayName
          unlockedDescription
          lockedDescription
          unlockedIconId
          lockedIconId
          XP
          flavorText
          unlockedIconLink
          lockedIconLink
          tier {
            name
            hexColor
            min
            max
          }
          rarity {
            percent
          }
        }
      }
    }
  }
}
";

pub const EGL_GAME_ACHIEVEMENTS_USER_QUERY: &str = r"
query PlayerAchievement($epicAccountId: String!, $sandboxId: String!) {
  PlayerAchievement {
    playerAchievementGameRecordsBySandbox(epicAccountId: $epicAccountId, sandboxId: $sandboxId) {
      records {
        totalXP
        totalUnlocked
        playerAwards {
          awardType
          unlockedDateTime
          achievementSetId
        }
        achievementSets {
          achievementSetId
          isBase
          totalUnlocked
          totalXP
        }
        playerAchievements {
          playerAchievement {
            sandboxId
            epicAccountId
            unlocked
            progress
            XP
            unlockDate
            achievementName
            isBase
            achievementSetId
          }
        }
      }
    }
  }
}
";

/// GraphQL request body posted to the store GraphQL endpoint.
/// Wire format: {"query": "...", "variables": {...}}.
#[derive(Debug, Clone, Serialize)]
pub struct GqlRequest {
    pub query: String,
    pub variables: serde_json::Value,
}

/// GraphQL response envelope. Python returns r.json() verbatim; this type
/// lets consumers deserialize typed responses instead.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GqlResponse<T> {
    pub data: T,
    #[serde(default)]
    pub errors: Vec<GqlError>,
}

/// GraphQL error entry.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GqlError {
    pub message: String,
    #[serde(default)]
    pub extensions: Option<serde_json::Value>,
}

/// Variables for partnerIntegrationQuery (uplay codes).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UplayCodesVariables {
    pub account_id: String,
}

/// Variables for redeemAllPendingCodes.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UplayRedeemVariables {
    pub account_id: String,
    pub uplay_account_id: String,
}

/// Variables for claimUplayCode.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UplayClaimVariables {
    pub account_id: String,
    pub uplay_account_id: String,
    pub game_id: String,
}

/// Variables for Achievement (game achievements).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EglGameAchievementsVariables {
    pub sandbox_id: String,
    pub locale: String,
}

/// Variables for PlayerAchievement (user achievements).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EglGameAchievementsUserVariables {
    pub sandbox_id: String,
    pub epic_account_id: String,
    pub locale: String,
}

// ---- Response shapes (EGS wire, camelCase) ----

/// Uplay entitlement code returned by accountUplayCodes.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UplayAccountCode {
    pub epic_account_id: String,
    pub game_id: String,
    pub uplay_account_id: String,
    pub region_code: String,
    pub redeemed_on_uplay: Option<String>,
    pub redemption_timestamp: Option<String>,
}

/// Entitlement block inside a uplay redeem/claim data entry.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UplayEntitlement {
    pub entitlement_id: String,
    pub catalog_item_id: String,
    pub entitlement_name: String,
    pub country: String,
}

/// One data entry of a uplay redeem/claim response.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UplayRedeemData {
    pub assignment_timestamp: Option<String>,
    pub epic_account_id: String,
    pub epic_entitlement: UplayEntitlement,
    pub game_id: String,
    pub redeemed_on_uplay: Option<String>,
    pub redemption_timestamp: Option<String>,
    pub region_code: String,
    pub uplay_account_id: String,
}

/// redeemAllPendingCodes / claimUplayCode response: { data: [...], success }.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UplayRedeemResult {
    pub data: Vec<UplayRedeemData>,
    pub success: bool,
}

/// productAchievementsRecordBySandbox payload.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProductAchievementsRecord {
    pub sandbox_id: String,
    pub total_achievements: i64,
    pub total_product_xp: i64,
    pub achievement_sets: Vec<AchievementSet>,
    pub platinum_rarity: AchievementRarity,
    pub achievements: Vec<AchievementWithWrapper>,
}

/// One achievement set.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AchievementSet {
    pub achievement_set_id: String,
    pub is_base: bool,
    pub total_achievements: i64,
    pub total_xp: i64,
}

/// { percent } rarity block.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AchievementRarity {
    pub percent: f64,
}

/// Wrapper matching the query's achievements { achievement { ... } } nesting.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AchievementWithWrapper {
    pub achievement: Achievement,
}

/// One achievement.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Achievement {
    pub name: String,
    pub hidden: bool,
    pub is_base: bool,
    pub unlocked_display_name: String,
    pub locked_display_name: String,
    pub unlocked_description: String,
    pub locked_description: String,
    pub unlocked_icon_id: String,
    pub locked_icon_id: String,
    pub xp: i64,
    pub flavor_text: String,
    pub unlocked_icon_link: String,
    pub locked_icon_link: String,
    pub tier: AchievementTier,
    pub rarity: AchievementRarity,
}

/// Achievement tier.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AchievementTier {
    pub name: String,
    pub hex_color: String,
    pub min: i64,
    pub max: i64,
}

/// playerAchievementGameRecordsBySandbox payload.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayerAchievementGameRecords {
    pub records: Vec<PlayerAchievementRecord>,
}

/// One record block.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayerAchievementRecord {
    pub total_xp: i64,
    pub total_unlocked: i64,
    pub player_awards: Vec<PlayerAward>,
    pub achievement_sets: Vec<AchievementSet>,
    pub player_achievements: Vec<PlayerAchievementWithWrapper>,
}

/// One player award.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayerAward {
    pub award_type: String,
    pub unlocked_date_time: String,
    pub achievement_set_id: String,
}

/// Wrapper matching playerAchievements { playerAchievement { ... } }.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayerAchievementWithWrapper {
    pub player_achievement: PlayerAchievementDetail,
}

/// One player achievement detail.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayerAchievementDetail {
    pub sandbox_id: String,
    pub epic_account_id: String,
    pub unlocked: bool,
    pub progress: i64,
    pub xp: i64,
    pub unlock_date: String,
    pub achievement_name: String,
    pub is_base: bool,
    pub achievement_set_id: String,
}

impl GqlRequest {
    pub fn new(query: &str, variables: serde_json::Value) -> Self {
        Self {
            query: query.to_string(),
            variables,
        }
    }
}
