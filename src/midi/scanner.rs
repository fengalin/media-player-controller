use std::sync::Arc;

use super::port::{Direction, InOutManager};

enum State {
    Static,
    SamePortNames {
        port_name_iter: std::vec::IntoIter<Arc<str>>,
    },
    Combinations {
        port_out_name_iter: std::vec::IntoIter<Arc<str>>,
        cur_port_out_name: Option<Arc<str>>,
        port_in_names: Vec<Arc<str>>,
        port_in_name_iter: std::vec::IntoIter<Arc<str>>,
    },
}

pub struct Scanner {
    state: State,
}

impl Scanner {
    pub fn new() -> Self {
        Self {
            state: State::Static,
        }
    }

    pub fn is_scanning(&self) -> bool {
        !matches!(self.state, State::Static)
    }

    pub fn abort(&mut self) {
        self.state = State::Static;
    }

    /// Attempts to connect the next port or port combination.
    ///
    /// First tries in and out ports sharing the same name. If none
    /// could be connected, falls back to trying every out port with
    /// every in port of a different name.
    ///
    /// Returns the connected port name, or `None` when all
    /// combinations are exhausted.
    pub fn next(mut self, manager: &mut InOutManager) -> (Self, Option<Arc<str>>) {
        loop {
            match self.state {
                State::Static => {
                    let port_names: Vec<Arc<str>> = manager.ins.list().collect();
                    self.state = State::SamePortNames {
                        port_name_iter: port_names.into_iter(),
                    };
                }
                State::SamePortNames {
                    ref mut port_name_iter,
                } => {
                    for port_name in port_name_iter.by_ref() {
                        if manager.connect(Direction::In, port_name.clone()).is_ok()
                            && manager.connect(Direction::Out, port_name.clone()).is_ok()
                        {
                            return (self, Some(port_name));
                        }
                    }

                    let out_names: Vec<Arc<str>> = manager.outs.list().collect();
                    let in_names: Vec<Arc<str>> = manager.ins.list().collect();
                    self.state = State::Combinations {
                        port_out_name_iter: out_names.into_iter(),
                        cur_port_out_name: None,
                        port_in_names: in_names.clone(),
                        port_in_name_iter: in_names.into_iter(),
                    };
                }
                State::Combinations {
                    ref mut port_out_name_iter,
                    ref mut cur_port_out_name,
                    ref port_in_names,
                    ref mut port_in_name_iter,
                } => {
                    if let Some(out_name) = cur_port_out_name.as_ref() {
                        for in_name in port_in_name_iter.by_ref() {
                            if &in_name == out_name {
                                continue;
                            }
                            if manager.connect(Direction::In, in_name.clone()).is_ok() {
                                return (self, Some(in_name.clone()));
                            }
                        }
                        *cur_port_out_name = None;
                    }

                    loop {
                        match port_out_name_iter.next() {
                            Some(out_name) => {
                                if manager.connect(Direction::Out, out_name.clone()).is_err() {
                                    continue;
                                }
                                *cur_port_out_name = Some(out_name);
                                *port_in_name_iter = port_in_names.clone().into_iter();
                                break;
                            }
                            None => {
                                self.state = State::Static;
                                return (self, None);
                            }
                        }
                    }
                }
            }
        }
    }
}

impl Default for Scanner {
    fn default() -> Self {
        Self::new()
    }
}
