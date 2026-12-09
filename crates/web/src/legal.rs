//! The two pages Google asks for before it will verify the sign-in screen: what this app is,
//! what it does with an account, and how to get the data out or gone.
//!
//! They render at `/privacy` and `/terms` with no session, because a reviewer who has not
//! signed in still has to be able to read them. Every claim here maps to something the app
//! actually does — the export and delete buttons on the account screen, the redacted tokens in
//! the connector store — so the page does not promise a control the app does not offer.

use dioxus::prelude::*;

/// `/privacy` — the policy the consent screen links to.
#[component]
pub fn Privacy() -> Element {
    rsx! {
        main { class: "legal", id: "privacy",
            header { class: "legal-head",
                h1 { class: "legal-title", "Privacy" }
                p { class: "legal-line", "What Strands does with your account, and what it does not." }
            }
            section { class: "legal-section",
                h2 { class: "legal-heading", "What this is" }
                p { class: "legal-p",
                    "Strands is a personal notebook at strands.maklab.net: you save a note or a link, \
                     it is filed under a tag, and the app can judge and summarise what a tag has \
                     collected. It is run by one developer as a personal project, not a company."
                }
            }
            section { class: "legal-section",
                h2 { class: "legal-heading", "What is collected" }
                ul { class: "legal-list",
                    li {
                        strong { "Signing in. " }
                        "Google returns your account identifier, email address, name and profile \
                         picture. They identify your account so your notes stay yours."
                    }
                    li {
                        strong { "What you write. " }
                        "The notes, links, tags and summaries you create, and the places you save \
                         from Google Maps."
                    }
                    li {
                        strong { "Google Photos, only if you connect it. " }
                        "The connect flow opens Google's photo picker and you choose the items. \
                         Strands receives the items you picked and nothing else: it never lists or \
                         reads your library, and it cannot see photos you did not select."
                    }
                }
            }
            section { class: "legal-section",
                h2 { class: "legal-heading", "What is done with it" }
                p { class: "legal-p",
                    "Only what the app needs to work. Your text is sent to a language model to \
                     produce the tags and summaries you ask for; the chosen photos are resized into \
                     previews and kept with the note they were attached to. Nothing is sold, rented \
                     or shared with advertisers, there is no analytics or tracking script on any \
                     screen, and no data is used to train a model."
                }
                p { class: "legal-p",
                    "Strands's use of information received from Google APIs adheres to the \
                     Google API Services User Data Policy, including the Limited Use requirements."
                }
            }
            section { class: "legal-section",
                h2 { class: "legal-heading", "Where it is kept" }
                p { class: "legal-p",
                    "In a Postgres database the developer operates, one row per user: every query is \
                     scoped to the signed-in account. Connector tokens are encrypted before they are \
                     stored, and no token is written to a log."
                }
            }
            section { class: "legal-section",
                h2 { class: "legal-heading", "Getting it out, or gone" }
                p { class: "legal-p",
                    "On the Account screen, Export my data downloads everything you have written as \
                     one JSON file, and Delete my data erases your tags, threads, notes, summaries, \
                     places and the stored Google connection, leaving the account itself intact. \
                     Deleting the app's copy of a Google token does not revoke the grant: revoke that \
                     yourself at myaccount.google.com/permissions whenever you like."
                }
                p { class: "legal-p",
                    "Any request about your data can also be sent to the address below, and it will \
                     be answered within 30 days."
                }
            }
            section { class: "legal-section",
                h2 { class: "legal-heading", "Contact" }
                p { class: "legal-p",
                    a { class: "legal-link", href: "mailto:joe3rdwash@gmail.com", "joe3rdwash@gmail.com" }
                }
            }
            footer { class: "legal-foot",
                a { class: "legal-link", href: "/", "Back to Strands" }
                a { class: "legal-link", href: "/terms", "Terms" }
            }
        }
    }
}

/// `/terms` — short on purpose: the app hands your own content back to you and promises little.
#[component]
pub fn Terms() -> Element {
    rsx! {
        main { class: "legal", id: "terms",
            header { class: "legal-head",
                h1 { class: "legal-title", "Terms" }
                p { class: "legal-line", "The short version: your notes are yours, the app is provided as-is." }
            }
            section { class: "legal-section",
                h2 { class: "legal-heading", "Your content stays yours" }
                p { class: "legal-p",
                    "Everything you save belongs to you. Strands stores it, shows it back to you and \
                     exports it on request; it claims no licence over it and does not publish it."
                }
            }
            section { class: "legal-section",
                h2 { class: "legal-heading", "Use it sensibly" }
                p { class: "legal-p",
                    "Sign in with your own Google account, and do not use Strands to store material \
                     you have no right to keep or to attack the service. Access may be withdrawn from \
                     an account that does either."
                }
            }
            section { class: "legal-section",
                h2 { class: "legal-heading", "No warranty" }
                p { class: "legal-p",
                    "Strands is a personal project offered free of charge, without warranty of any \
                     kind. It may change or stop, and you should not rely on it as the only copy of \
                     anything you cannot afford to lose — Export my data exists for exactly that."
                }
            }
            section { class: "legal-section",
                h2 { class: "legal-heading", "Contact" }
                p { class: "legal-p",
                    a { class: "legal-link", href: "mailto:joe3rdwash@gmail.com", "joe3rdwash@gmail.com" }
                }
            }
            footer { class: "legal-foot",
                a { class: "legal-link", href: "/", "Back to Strands" }
                a { class: "legal-link", href: "/privacy", "Privacy" }
            }
        }
    }
}
