//! The time zones a second column of hours can follow: the big places of the world, named by
//! their city, and what their clocks say at a moment. The rules come with the app (`chrono-tz`),
//! nothing is asked of anyone.

use chrono::{DateTime, NaiveDateTime, Offset as _, TimeZone, Utc};
use chrono_tz::Tz;

/// A time zone, known by its name in the zone database ("America/New_York").
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Clock(Tz);

impl Clock {
    /// The zone of that name, also one that is not in `all`.
    pub fn named(name: &str) -> Option<Clock> {
        name.parse().ok().map(Clock)
    }

    pub fn name(self) -> &'static str {
        self.0.name()
    }

    /// Its city, in English: "New York".
    pub fn city(self) -> String {
        let name = self.name();
        name.rsplit('/').next().unwrap_or(name).replace('_', " ")
    }

    /// How many minutes its clocks are ahead of UTC at `at`.
    pub fn ahead(self, at: DateTime<Utc>) -> i32 {
        let offset = self.0.offset_from_utc_datetime(&at.naive_utc());
        offset.fix().local_minus_utc() / 60
    }

    /// What its clocks say at `at`.
    pub fn says(self, at: DateTime<Utc>) -> NaiveDateTime {
        at.with_timezone(&self.0).naive_local()
    }
}

/// The zones to choose from, by the name of their city.
pub fn all() -> Vec<Clock> {
    let mut all: Vec<Clock> = CITIES.split_whitespace().filter_map(Clock::named).collect();
    all.sort_by_key(|clock| clock.city());
    all
}

/// One place for each clock people live by, and the biggest cities that share one.
const CITIES: &str = "
UTC
Africa/Abidjan Africa/Accra Africa/Addis_Ababa Africa/Algiers Africa/Cairo Africa/Casablanca
Africa/Dakar Africa/Dar_es_Salaam Africa/Harare Africa/Johannesburg Africa/Kampala Africa/Khartoum
Africa/Kigali Africa/Kinshasa Africa/Lagos Africa/Luanda Africa/Maputo Africa/Nairobi Africa/Tripoli
Africa/Tunis Africa/Windhoek
America/Anchorage America/Argentina/Buenos_Aires America/Asuncion America/Barbados America/Bogota
America/Caracas America/Chicago America/Costa_Rica America/Denver America/Detroit America/Edmonton
America/El_Salvador America/Fortaleza America/Guatemala America/Guayaquil America/Halifax
America/Havana America/Jamaica America/La_Paz America/Lima America/Los_Angeles America/Managua
America/Manaus America/Martinique America/Mexico_City America/Monterrey America/Montevideo
America/New_York America/Nuuk America/Panama America/Phoenix America/Port-au-Prince
America/Puerto_Rico America/Regina America/Santiago America/Santo_Domingo America/Sao_Paulo
America/St_Johns America/Tegucigalpa America/Tijuana America/Toronto America/Vancouver
America/Winnipeg
Asia/Almaty Asia/Amman Asia/Baghdad Asia/Bahrain Asia/Baku Asia/Bangkok Asia/Beirut Asia/Bishkek
Asia/Brunei Asia/Colombo Asia/Damascus Asia/Dhaka Asia/Dubai Asia/Ho_Chi_Minh Asia/Hong_Kong
Asia/Irkutsk Asia/Jakarta Asia/Jerusalem Asia/Kabul Asia/Kamchatka Asia/Karachi Asia/Kathmandu
Asia/Kolkata Asia/Krasnoyarsk Asia/Kuala_Lumpur Asia/Kuwait Asia/Macau Asia/Manila Asia/Muscat
Asia/Nicosia Asia/Novosibirsk Asia/Omsk Asia/Phnom_Penh Asia/Pyongyang Asia/Qatar Asia/Riyadh
Asia/Seoul Asia/Shanghai Asia/Singapore Asia/Taipei Asia/Tashkent Asia/Tbilisi Asia/Tehran
Asia/Thimphu Asia/Tokyo Asia/Ulaanbaatar Asia/Vientiane Asia/Vladivostok Asia/Yakutsk Asia/Yangon
Asia/Yekaterinburg Asia/Yerevan
Atlantic/Azores Atlantic/Canary Atlantic/Cape_Verde Atlantic/Reykjavik
Australia/Adelaide Australia/Brisbane Australia/Darwin Australia/Hobart Australia/Melbourne
Australia/Perth Australia/Sydney
Europe/Amsterdam Europe/Andorra Europe/Athens Europe/Belgrade Europe/Berlin Europe/Bratislava
Europe/Brussels Europe/Bucharest Europe/Budapest Europe/Chisinau Europe/Copenhagen Europe/Dublin
Europe/Helsinki Europe/Istanbul Europe/Kaliningrad Europe/Kyiv Europe/Lisbon Europe/Ljubljana
Europe/London Europe/Luxembourg Europe/Madrid Europe/Malta Europe/Minsk Europe/Monaco Europe/Moscow
Europe/Oslo Europe/Paris Europe/Prague Europe/Riga Europe/Rome Europe/Samara Europe/Sarajevo
Europe/Skopje Europe/Sofia Europe/Stockholm Europe/Tallinn Europe/Tirane Europe/Vienna
Europe/Vilnius Europe/Warsaw Europe/Zagreb Europe/Zurich
Indian/Maldives Indian/Mauritius Indian/Reunion
Pacific/Apia Pacific/Auckland Pacific/Chatham Pacific/Fiji Pacific/Guam Pacific/Honolulu
Pacific/Kiritimati Pacific/Marquesas Pacific/Noumea Pacific/Port_Moresby Pacific/Tahiti
Pacific/Tongatapu
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_city_of_the_list_is_known_and_named_once() {
        let all = all();
        assert_eq!(all.len(), CITIES.split_whitespace().count());
        let mut cities: Vec<String> = all.iter().map(|clock| clock.city()).collect();
        assert!(cities.is_sorted());
        cities.dedup();
        assert_eq!(cities.len(), all.len());
        assert!(cities.contains(&"New York".to_string()));
        assert!(Clock::named("Mars/Olympus").is_none());
    }

    #[test]
    fn a_clock_follows_its_summer_time_and_its_half_hours() {
        let at = |month| Utc.with_ymd_and_hms(2027, month, 12, 23, 0, 0).unwrap();
        let new_york = Clock::named("America/New_York").unwrap();
        assert_eq!((new_york.ahead(at(1)), new_york.ahead(at(7))), (-300, -240));
        let delhi = Clock::named("Asia/Kolkata").unwrap();
        assert_eq!(delhi.ahead(at(1)), 330);
        assert_eq!(delhi.says(at(1)).to_string(), "2027-01-13 04:30:00");
    }
}
